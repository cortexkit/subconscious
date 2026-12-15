import CryptoKit
import Foundation
import XCTest
@testable import SubcFed

final class FedExistingNoisePublicKeyTests: XCTestCase {
    func testStoredKeyReturnsItsPublicHalfAndCreatesNothing() async throws {
        let stored = Curve25519.KeyAgreement.PrivateKey()
        let backing = RecordingKeychainBacking(read: .item(stored.rawRepresentation))
        let store = FedKeychainPrivateKeyStore(backing: backing)

        let publicKey = try await store.existingNoisePublicKey()

        XCTAssertEqual(publicKey, stored.publicKey.rawRepresentation)
        let writes = await backing.writes
        XCTAssertEqual(writes, 0)
        let provenance = await store.noiseKeyProvenance()
        XCTAssertEqual(provenance, .unknown)
    }

    func testMissingKeyReturnsNilAndCreatesNothing() async throws {
        let backing = RecordingKeychainBacking(read: .absent)
        let store = FedKeychainPrivateKeyStore(backing: backing)

        let publicKey = try await store.existingNoisePublicKey()

        XCTAssertNil(publicKey)
        let writes = await backing.writes
        XCTAssertEqual(writes, 0)
        let provenance = await store.noiseKeyProvenance()
        XCTAssertEqual(provenance, .unknown)
    }

    func testReadFailureThrowsAndCreatesNothing() async throws {
        let backing = RecordingKeychainBacking(read: .failure)
        let store = FedKeychainPrivateKeyStore(backing: backing)

        do {
            _ = try await store.existingNoisePublicKey()
            XCTFail("A Keychain read failure must not return a key")
        } catch FedFailure.storeUnavailable {}
        let writes = await backing.writes
        XCTAssertEqual(writes, 0)
    }

    func testMalformedStoredItemThrowsAndCreatesNothing() async throws {
        let backing = RecordingKeychainBacking(read: .item(Data(repeating: 0x11, count: 7)))
        let store = FedKeychainPrivateKeyStore(backing: backing)

        do {
            _ = try await store.existingNoisePublicKey()
            XCTFail("An item that isn't an X25519 key must not return a key")
        } catch {}
        let writes = await backing.writes
        XCTAssertEqual(writes, 0)
    }
}

private actor RecordingKeychainBacking: FedKeychainBacking {
    enum Read {
        case item(Data)
        case absent
        case failure
    }

    private let read: Read
    private(set) var writes = 0

    init(read: Read) {
        self.read = read
    }

    func readItem(service _: String, account _: String, accessGroup _: String?) async throws -> Data? {
        switch read {
        case .item(let data): return data
        case .absent: return nil
        case .failure: throw FedFailure.storeUnavailable
        }
    }

    func addItemIfAbsent(_: Data, service _: String, account _: String, accessGroup _: String?) async throws -> Bool {
        writes += 1
        return true
    }

    func updateItem(_: Data, service _: String, account _: String, accessGroup _: String?) async throws {
        writes += 1
    }
}
