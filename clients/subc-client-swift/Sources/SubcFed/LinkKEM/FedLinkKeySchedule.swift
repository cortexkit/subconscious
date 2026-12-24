import CryptoKit
import Foundation

/// The two keys that replace the Noise keys once both hellos are through.
/// CryptoKit clears a `SymmetricKey` when the last copy goes away.
struct FedLinkKeys: Sendable {
    let dialerToAcceptor: SymmetricKey
    let acceptorToDialer: SymmetricKey
}

/// Makes the new keys of a session from both of its key exchanges.
///
/// The result has to be safe if either exchange holds:
/// - Somebody who breaks X25519 one day can read both hellos in a recording,
///   but doesn't know the ML-KEM secret.
/// - Somebody who breaks ML-KEM doesn't know the two random values, because
///   they travelled inside the Noise session.
/// The handshake hash alone can't do the second job: everything that goes into
/// it may be known to an attacker. It is the salt, which ties the keys to this
/// one session, and the hash over the ML-KEM key and ciphertext ties them to
/// this one exchange.
enum FedLinkKeySchedule {
    static let dialerToAcceptorLabel = "ck-link-pq-v1 dialer to acceptor"
    static let acceptorToDialerLabel = "ck-link-pq-v1 acceptor to dialer"

    /// The labels and the order of the inputs are part of the wire contract:
    /// the computer derives the same keys from the same bytes.
    static func derive(
        handshakeHash: Data,
        sharedSecret: SymmetricKey,
        acceptorRandom: FedSecretBytes,
        dialerRandom: FedSecretBytes,
        encapsulationKey: Data,
        ciphertext: Data
    ) -> FedLinkKeys {
        let secretLength = sharedSecret.bitCount / 8
        let inputs = FedSecretBytes(
            count: secretLength + acceptorRandom.count + dialerRandom.count
        ) { target in
            func put(_ part: some ContiguousBytes, at offset: Int) {
                part.withUnsafeBytes { source in
                    UnsafeMutableRawBufferPointer(rebasing: target[offset..<(offset + source.count)])
                        .copyMemory(from: source)
                }
            }
            put(sharedSecret, at: 0)
            put(acceptorRandom, at: secretLength)
            put(dialerRandom, at: secretLength + acceptorRandom.count)
        }
        let inputKey = SymmetricKey(data: inputs)

        var exchange = SHA256()
        exchange.update(data: encapsulationKey)
        exchange.update(data: ciphertext)
        let exchangeHash = Data(exchange.finalize())

        // CryptoKit extracts and expands in one step here, so the key in
        // between never comes into memory that this library would have to clear.
        func key(_ label: String) -> SymmetricKey {
            HKDF<SHA256>.deriveKey(
                inputKeyMaterial: inputKey, salt: handshakeHash,
                info: Data(label.utf8) + exchangeHash, outputByteCount: 32
            )
        }
        return FedLinkKeys(
            dialerToAcceptor: key(dialerToAcceptorLabel),
            acceptorToDialer: key(acceptorToDialerLabel)
        )
    }
}
