import Foundation
import XCTest
@testable import SubcFed

final class FedIdentityResetTests: XCTestCase {
    func testReplacesKeyInPlaceWhileAnotherStoreReads() async throws {
        let directory = try makeDirectory()
        defer { try? FileManager.default.removeItem(at: directory) }
        let backing = ResetKeychainBacking(existing: FedPublicTestSupport.localPrivateKey)
        let writer = makeKeyStore(backing)
        let reader = makeKeyStore(backing)
        let oldKey = try await writer.staticPublicKey()
        let store = FedSQLiteStateStore(directoryURL: directory)
        await backing.beforeUpdate {
            let duringUpdate = try await reader.staticPublicKey()
            XCTAssertEqual(duringUpdate, oldKey)
            do {
                _ = try await store.open(localPublicKey: oldKey)
                XCTFail("An open during rotation acquired the reset lock")
            } catch is FedStateStoreInUse {}
        }

        let newKey = try await FedIdentityReset.replaceNoiseKey(keyStore: writer, stateStore: store) {
            XCTAssertEqual($0, oldKey)
        }

        XCTAssertNotEqual(newKey, oldKey)
        XCTAssertTrue(FedDialerKey.isDialerKey(newKey))
        let writerRead = try await writer.staticPublicKey()
        let readerRead = try await reader.staticPublicKey()
        XCTAssertEqual(writerRead, newKey)
        XCTAssertEqual(readerRead, newKey)
        let operations = await backing.operations
        XCTAssertEqual(operations, [.read, .read, .update, .read, .read, .read])
    }

    func testResetErasesOldStateAndNextClientDoesNotFence() async throws {
        let directory = try makeDirectory()
        defer { try? FileManager.default.removeItem(at: directory) }
        let backing = ResetKeychainBacking(existing: FedPublicTestSupport.localPrivateKey)
        let writer = makeKeyStore(backing)
        let oldKey = try await writer.staticPublicKey()
        let peer = try FedPublicTestSupport.humanProfile().responderStaticPublicKey
        let oldStore = FedSQLiteStateStore(directoryURL: directory)
        _ = try await oldStore.open(localPublicKey: oldKey)
        try await oldStore.observePeerHello(responderStaticPublicKey: peer, peerIncarnation: "peer-incarnation",
                                           peerLedgerEpoch: "peer-epoch", peerMachineID: "old-computer")
        try await oldStore.poisonLedgerEpoch(responderStaticPublicKey: peer, epoch: "poisoned")
        try await oldStore.acknowledgeReenrollment(.init(enrollmentID: "old-enrollment", atMs: 1))
        _ = try await oldStore.reserveCatalogGeneration()
        let settled = try await oldStore.reserveEffectSequenceAndCommitIntent(
            responderStaticPublicKey: peer, peerLedgerEpoch: "peer-epoch",
            peerIncarnation: "peer-incarnation", retainingOutcome: true
        )
        try await oldStore.commitTerminal(effect: settled, responderStaticPublicKey: peer, disposition: .recorded,
                                          terminalBody: Data("result".utf8), terminalKind: "ok", terminalCode: nil)
        _ = try await oldStore.reserveEffectSequenceAndCommitIntent(
            responderStaticPublicKey: peer, peerLedgerEpoch: "peer-epoch", peerIncarnation: "peer-incarnation"
        )
        let before = try await oldStore.snapshot()
        try await oldStore.close()
        try seedExtraRows(in: directory, peer: peer, settled: settled)
        try checkRowCounts(in: directory, empty: false)
        let legacy = ["fed-state.json", "fed-state.json.migrated", "fed-state.sqlite-wal",
                      "fed-state.sqlite-shm", "fed-state.sqlite-journal", "fed-state.sqlite.building"]
            .map { directory.appendingPathComponent($0) }
        for url in legacy { try oldKey.write(to: url) }

        let newKey = try await FedIdentityReset.replaceNoiseKey(
            keyStore: writer, stateStore: FedSQLiteStateStore(directoryURL: directory), eraseReceipts: { _ in }
        )

        for url in legacy { XCTAssertFalse(FileManager.default.fileExists(atPath: url.path), url.lastPathComponent) }
        let restarted = FedSQLiteStateStore(directoryURL: directory)
        let reader = makeKeyStore(backing, companionAccount: nil)
        let networkReads = NetworkReadCounter()
        let client = SubcFedClient(
            profile: try FedPublicTestSupport.humanProfile(), keyStore: reader, stateStore: restarted,
            observedNetwork: {
                await networkReads.increment()
                return try! FedPublicTestSupport.observedHomeLAN()
            }
        )
        do {
            try await client.connect()
        } catch let failure as FedFailure {
            XCTAssertNotEqual(failure, .storeLossReenrollmentRequired)
        }
        await client.disconnect()
        let observed = await networkReads.count
        let provenance = await reader.noiseKeyProvenance()
        XCTAssertEqual(observed, 1, "A restarted client must reach candidate selection")
        XCTAssertEqual(provenance, .preexisting)
        let after = try await restarted.snapshot()
        XCTAssertEqual(after.localPublicKey, newKey)
        XCTAssertEqual(after.localIdentityDigest, FedStateDocument.identityDigest(forPublicKey: newKey))
        XCTAssertNotEqual(after.global.localIncarnation, before.global.localIncarnation)
        XCTAssertNotEqual(after.global.localLedgerEpoch, before.global.localLedgerEpoch)
        XCTAssertEqual(after.global.effectSequenceHighWater, 0)
        XCTAssertEqual(after.global.catalogGenerationHighWater, 0)
        XCTAssertNil(after.reenrollmentAcknowledgment)
        XCTAssertTrue(after.destinations.isEmpty)
        try await restarted.close()
        try checkRowCounts(in: directory, empty: true)
    }

    func testResetRefusesAnOpenStoreWithoutReadingKeychain() async throws {
        let directory = try makeDirectory()
        defer { try? FileManager.default.removeItem(at: directory) }
        let backing = ResetKeychainBacking(existing: FedPublicTestSupport.localPrivateKey)
        let owner = FedSQLiteStateStore(directoryURL: directory)
        _ = try await owner.open(localPublicKey: FedPublicTestSupport.localPublicKey())
        for store in [owner, FedSQLiteStateStore(directoryURL: directory)] {
            do {
                _ = try await FedIdentityReset.replaceNoiseKey(keyStore: makeKeyStore(backing), stateStore: store)
                XCTFail("Expected reset to refuse an owned state store")
            } catch let error as FedIdentityResetError {
                XCTAssertEqual(error, .stateStoreInUse)
            }
        }
        let operations = await backing.operations
        XCTAssertTrue(operations.isEmpty)
        try await owner.close()
    }

    func testResetWithoutAKeyUsesFirstLoadCreation() async throws {
        let directory = try makeDirectory()
        defer { try? FileManager.default.removeItem(at: directory) }
        let backing = ResetKeychainBacking(existing: nil)
        let writer = makeKeyStore(backing)
        let store = FedSQLiteStateStore(directoryURL: directory)
        let key = try await FedIdentityReset.replaceNoiseKey(keyStore: writer, stateStore: store)
        let reader = try await makeKeyStore(backing).staticPublicKey()
        XCTAssertEqual(reader, key)
        let operations = await backing.operations
        XCTAssertEqual(operations, [.read, .read, .add, .read])
        let opened = try await store.open(localPublicKey: key)
        XCTAssertFalse(opened.created)
        XCTAssertTrue(opened.document.destinations.isEmpty)
        try await store.close()
    }

    func testReceiptEraseFailureLeavesTheOldKeyAndDatabaseInPlace() async throws {
        let directory = try makeDirectory()
        defer { try? FileManager.default.removeItem(at: directory) }
        let backing = ResetKeychainBacking(existing: FedPublicTestSupport.localPrivateKey)
        let writer = makeKeyStore(backing)
        let oldKey = try await writer.staticPublicKey()
        let oldStore = FedSQLiteStateStore(directoryURL: directory)
        let oldState = try await oldStore.open(localPublicKey: oldKey)
        try await oldStore.close()

        let store = FedSQLiteStateStore(directoryURL: directory)
        do {
            _ = try await FedIdentityReset.replaceNoiseKey(keyStore: writer, stateStore: store) { retiredKey in
                XCTAssertEqual(retiredKey, oldKey)
                throw FedRemotePairingError.storageUnavailable
            }
            XCTFail("Expected reset to fail without erasing the old pairing receipts")
        } catch let error as FedIdentityResetError {
            XCTAssertEqual(error, .pairingReceiptsUnavailable)
        }

        let afterKey = try await writer.staticPublicKey()
        XCTAssertEqual(afterKey, oldKey)
        let afterState = try await store.open(localPublicKey: oldKey)
        XCTAssertFalse(afterState.created)
        XCTAssertEqual(afterState.document, oldState.document)
        try await store.close()
    }

    func testPairingReceiptScopeMatchesOnlyTheLocalIdentity() {
        let old = String(repeating: "01", count: 32)
        let peer = String(repeating: "ab", count: 32)
        for scope in ["account:\(old)", "other:account:\(old)", "other:account:\(old):\(peer):batch"] {
            XCTAssertTrue(FedRemotePairReceipt.scope(scope, namesIdentity: old), scope)
        }
        for scope in ["account:\(old):\(peer)", "account:\(peer):\(old):batch", "account:\(old):\(peer):batch:extra",
                      "account:\(old):target:batch", "account:\(old):\(peer):\(peer):batch"] {
            XCTAssertFalse(FedRemotePairReceipt.scope(scope, namesIdentity: old), scope)
        }
    }

    func testErasesSeparateShareFilesAndKeepsLockInodes() async throws {
        let root = try makeDirectory()
        defer { try? FileManager.default.removeItem(at: root) }
        let directory = FedShareDirectory(directoryURL: root)
        let ledger = FedShareLedger(directoryURL: root)
        try FileManager.default.createDirectory(at: ledger.payloadDirectoryURL, withIntermediateDirectories: false)
        let files = [directory.fileURL, ledger.fileURL, ledger.payloadDirectoryURL.appendingPathComponent("old-payload")]
        for url in files { try Data([1]).write(to: url) }
        let locks = [directory.fileURL.appendingPathExtension("lock"), ledger.lockURL]
        for url in locks { try Data().write(to: url) }
        let inodes = try locks.map { try FileManager.default.attributesOfItem(atPath: $0.path)[.systemFileNumber] as? NSNumber }

        try await FedIdentityReset.eraseShareState(directory: directory, ledger: ledger)
        try await FedIdentityReset.eraseShareState(directory: directory, ledger: ledger)

        for url in files + [ledger.payloadDirectoryURL] {
            XCTAssertFalse(FileManager.default.fileExists(atPath: url.path), url.lastPathComponent)
        }
        for (url, inode) in zip(locks, inodes) {
            XCTAssertNotNil(inode)
            let actualInode = try FileManager.default.attributesOfItem(atPath: url.path)[.systemFileNumber] as? NSNumber
            XCTAssertEqual(actualInode, inode)
        }
    }

    private func makeKeyStore(_ backing: ResetKeychainBacking, companionAccount: String? = "companion") -> FedKeychainPrivateKeyStore {
        FedKeychainPrivateKeyStore(service: "reset.test", noiseAccount: "noise", companionAccount: companionAccount,
                                   noiseAccessGroup: "share", companionAccessGroup: "app", backing: backing)
    }

    private func makeDirectory() throws -> URL {
        let url = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString, isDirectory: true)
        try FileManager.default.createDirectory(at: url, withIntermediateDirectories: false)
        return url
    }

    private func database(in directory: URL) throws -> FedSQLiteConnection {
        try FedSQLiteConnection.open(path: directory.appendingPathComponent(FedSQLiteStateStore.databaseFileName).path,
                                     flags: FedSQLiteStateStore.openFlags)
    }

    private func seedExtraRows(in directory: URL, peer: Data, settled: FedEffectID) throws {
        let db = try database(in: directory)
        defer { try? db.close() }
        try db.run("INSERT INTO device_approval_seen (id, marks) VALUES (1, ?)", [.blob(Data("old marks".utf8))])
        try db.run(
            "INSERT INTO confirmed_range (responder_fp, incarnation, from_seq, to_seq) VALUES (?, ?, ?, ?)",
            [.text(FedStateDocument.destinationKey(forResponderPublicKey: peer)), .text(settled.incarnation),
             .unsigned(settled.seq), .unsigned(settled.seq)]
        )
    }

    private func checkRowCounts(in directory: URL, empty: Bool) throws {
        let db = try database(in: directory)
        defer { try? db.close() }
        for table in ["confirmed_range", "destination", "device_approval_seen", "effect", "peer_machine_id",
                      "poisoned_epoch", "retained_outcome"] {
            let query = try db.prepare("SELECT COUNT(*) FROM \(table)")
            XCTAssertTrue(try query.step())
            XCTAssertEqual(query.int64(0) == 0, empty, table)
        }
    }
}

private actor ResetKeychainBacking: FedKeychainBacking {
    enum Operation { case read, add, update }

    private var item: Data?
    private var duringUpdate: (@Sendable () async throws -> Void)?
    private(set) var operations: [Operation] = []

    init(existing: Data?) { item = existing }

    func beforeUpdate(_ callback: @escaping @Sendable () async throws -> Void) {
        duringUpdate = callback
    }

    func readItem(service: String, account: String, accessGroup: String?) async throws -> Data? {
        checkNoiseItem(service, account, accessGroup)
        operations.append(.read)
        return item
    }

    func addItemIfAbsent(_ data: Data, service: String, account: String, accessGroup: String?) async throws -> Bool {
        checkNoiseItem(service, account, accessGroup)
        operations.append(.add)
        guard item == nil else { return false }
        item = data
        return true
    }

    func updateItem(_ data: Data, service: String, account: String, accessGroup: String?) async throws {
        checkNoiseItem(service, account, accessGroup)
        operations.append(.update)
        let callback = duringUpdate
        duringUpdate = nil
        try await callback?()
        guard item != nil else { throw FedFailure.storeUnavailable }
        item = data
    }

    private func checkNoiseItem(_ service: String, _ account: String, _ accessGroup: String?) {
        XCTAssertEqual(service, "reset.test")
        XCTAssertEqual(account, "noise", "Reset must not touch the companion item")
        XCTAssertEqual(accessGroup, "share")
    }
}

private actor NetworkReadCounter {
    private(set) var count = 0
    func increment() { count += 1 }
}
