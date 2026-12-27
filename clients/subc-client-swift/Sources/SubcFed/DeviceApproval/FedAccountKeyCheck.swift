import CryptoKit
import Foundation

/// Checks that an account's signing key really comes from CortexKit.
///
/// A device gets that key in the reply to its joining and believes everything the key signs from then on. When
/// the request has ``requestHeaderField``, the account service adds a certificate for the key, signed with one of
/// CortexKit's own keys. The app finds that key in its verified list of CortexKit's signing keys; the rest is here.
///
/// If a check throws, the app keeps nothing of the reply: not the token, not the key and not the device list.
public struct FedAccountKeyCheck: Sendable {
    /// Send this header with every request that joins an account. Without it there is no certificate.
    public static let requestHeaderField = "CK-Account-Key"
    public static let requestHeaderValue = "1"
    /// What a key in CortexKit's list has to be for.
    public static let keyPurpose = "account-key"

    private static let format = "ck-account-key/v1"

    private let accountID: String
    private let activeKey: @Sendable (_ keyID: String) -> Data?

    /// - Parameters:
    ///   - accountID: the account that the person signed in to, not the one that the reply names.
    ///   - activeKey: the 32 bytes of the key with this id in the verified list, if its purpose is ``keyPurpose`` and
    ///     its state is active. A retired key doesn't count.
    public init(accountID: String, activeKey: @escaping @Sendable (_ keyID: String) -> Data?) {
        self.accountID = accountID
        self.activeKey = activeKey
    }

    /// The account's signing key of a reply to a joining without device approval. A reply that hands over an
    /// approved enrollment is read with ``DeviceApprovalCollectTrust/proven(_:)`` instead.
    ///
    /// Throws a ``DeviceApprovalError`` with the code `accountKeyIssuerUnknown` if the list doesn't have the key that
    /// signed the certificate: fetch the newest list once and try again. If it still isn't there, or with the code
    /// `accountKeyUnproven`, the device must not join.
    public func provenKey(inReply body: Data) throws -> RdvAccountSigningKeyPin {
        let reply = try ApprovalJSONObject(json: body)
        let key = try reply.object("account_signing_key")
        try key.exact(["key_id", "ed25519_pubkey_hex"])
        return try provenKey(key, in: reply)
    }

    func provenKey(_ key: ApprovalJSONObject, in reply: ApprovalJSONObject) throws -> RdvAccountSigningKeyPin {
        let field = "account_key_certificate"
        let unproven = DeviceApprovalError(code: .accountKeyUnproven, field: field)
        let document, issuer, signature, keyID, publicKey: String
        do {
            let certificate = try reply.object(field)
            try certificate.exact(["document", "key_id", "signature"])
            document = try certificate.string("document")
            issuer = try certificate.string("key_id")
            signature = try certificate.string("signature")
            keyID = try key.string("key_id")
            publicKey = try key.string("ed25519_pubkey_hex")
        } catch {
            throw unproven
        }
        // The document has one spelling for each account and key. Building it from what the device knows, instead of
        // reading it, leaves nothing to interpret: another account, a further member or another order all differ.
        guard [accountID, keyID].allSatisfy(Self.needsNoEscaping),
              document == "{\"account_id\":\"\(accountID)\",\"format\":\"\(Self.format)\",\"key_id\":\"\(keyID)\",\"public_key\":\"\(publicKey)\"}"
        else { throw unproven }
        guard let issuerKey = activeKey(issuer) else {
            throw DeviceApprovalError(code: .accountKeyIssuerUnknown, field: field)
        }
        let signed = Data(Self.format.utf8) + [0] + SHA256.hash(data: Data(document.utf8))
        guard let issuerKey = try? Curve25519.Signing.PublicKey(rawRepresentation: issuerKey),
              let signature = try? Data(hex: signature),
              issuerKey.isValidSignature(signature, for: signed),
              let proven = try? RdvAccountSigningKeyPin(keyId: keyID, ed25519PubkeyHex: publicKey)
        else { throw unproven }
        return proven
    }

    private static func needsNoEscaping(_ text: String) -> Bool {
        !text.isEmpty && text.utf8.allSatisfy { byte in
            switch byte {
            case UInt8(ascii: "a")...UInt8(ascii: "z"), UInt8(ascii: "A")...UInt8(ascii: "Z"),
                 UInt8(ascii: "0")...UInt8(ascii: "9"), UInt8(ascii: "-"), UInt8(ascii: "_"), UInt8(ascii: "."):
                true
            default:
                false
            }
        }
    }
}
