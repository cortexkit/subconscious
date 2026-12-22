import CryptoKit
import Foundation

/// How a phone or app chooses its static key.
///
/// Only the side with the lower static public key may open a relay. A phone or
/// app never waits for a relay that a computer opens, so with a higher key it
/// could reach that computer only directly: at home, but behind most mobile and
/// many home providers not from elsewhere. It therefore always takes a key whose
/// public part starts with a zero byte. Computers never take such a key.
enum FedDialerKey {
    static func isDialerKey(_ publicKey: Data) -> Bool {
        publicKey.first == 0
    }

    /// Takes 256 tries on average, a few milliseconds, once per installation.
    /// It leaves about 244 of an X25519 key's 252 random bits.
    static func generate(
        next: () -> Curve25519.KeyAgreement.PrivateKey = { Curve25519.KeyAgreement.PrivateKey() }
    ) -> Curve25519.KeyAgreement.PrivateKey {
        while true {
            let key = next()
            if isDialerKey(key.publicKey.rawRepresentation) { return key }
        }
    }
}
