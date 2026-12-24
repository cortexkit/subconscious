import CryptoKit
import Foundation

/// The dialer's half of ML-KEM-768. A protocol so that tests can replay a
/// recorded exchange (encapsulation makes its own randomness and can't be
/// repeated) and act as a system without it.
protocol FedLinkKEM: Sendable {
    /// Throws when `encapsulationKey` isn't a valid ML-KEM-768 key.
    func encapsulate(to encapsulationKey: Data) throws -> (ciphertext: Data, sharedSecret: SymmetricKey)
}

enum FedLinkKEMSizes {
    static let encapsulationKey = 1_184
    static let ciphertext = 1_088
    static let random = 32
}

/// CryptoKit's ML-KEM-768, which exists from iOS 26 and macOS 26 on.
enum FedSystemLinkKEM {
    /// Nil on an older system. This library still runs there, and then
    /// connects as it did before the exchange existed.
    static let ifAvailable: (any FedLinkKEM)? = {
        #if compiler(>=6.2)
        if #available(iOS 26.0, macOS 26.0, *) { return FedCryptoKitLinkKEM() }
        #endif
        return nil
    }()
}

// Older compilers come with SDKs that don't know the type.
#if compiler(>=6.2)
@available(iOS 26.0, macOS 26.0, *)
struct FedCryptoKitLinkKEM: FedLinkKEM {
    func encapsulate(to encapsulationKey: Data) throws -> (ciphertext: Data, sharedSecret: SymmetricKey) {
        let result = try MLKEM768.PublicKey(rawRepresentation: encapsulationKey).encapsulate()
        return (result.encapsulated, result.sharedSecret)
    }
}
#endif
