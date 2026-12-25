import CryptoKit
import Foundation
import XCTest
@testable import SubcFed

/// The published samples in `Fixtures/link-kem-v1`. The computer's own code made
/// them, so they show a difference between the two sides that tests of this
/// library against itself can't.
struct LinkSample {
    static let directory = URL(fileURLWithPath: #filePath).deletingLastPathComponent().deletingLastPathComponent()
        .appendingPathComponent("Fixtures/link-kem-v1")

    /// The two recordings of the session behind the handshake.
    enum Recording: String, CaseIterable {
        case oneMessageForEachHello = "one_noise_message_for_each_hello"
        case threeMessagesForEachHello = "each_hello_in_three_noise_messages"
    }

    struct Record {
        enum Key: String { case noise, dialerToAcceptor = "K_DA", acceptorToDialer = "K_AD" }
        let fromDialer: Bool
        let isHello: Bool
        let key: Key
        let nonce: UInt64
        let plaintext: Data
        /// The bytes on the wire, with the length in front.
        let wire: Data
    }

    /// One shape of `link_kem` in the computer's hello.
    struct Offer {
        enum Outcome: Equatable { case accepted, refused(byeCode: String) }
        let name: String
        let value: FedJSONValue
        let outcome: Outcome
    }

    let values: FedJSONObject

    init() throws { values = try Self.load("exchange.json") }

    private static func load(_ name: String) throws -> FedJSONObject {
        let object = try FedJSONObject(jsonData: Data(contentsOf: directory.appendingPathComponent(name)))
        guard object["version"] == .string("link-kem-v1") else { throw missing("version") }
        return object
    }

    private static func missing(_ name: String) -> any Error {
        NSError(domain: "LinkSample", code: 1, userInfo: [NSLocalizedDescriptionKey: "no value \(name)"])
    }

    func text(_ group: String, _ name: String) throws -> String {
        guard case .object(let object) = values[group], case .string(let text) = object[name] else {
            throw Self.missing("\(group).\(name)")
        }
        return text
    }

    func bytes(_ group: String, _ name: String) throws -> Data { try Data(hex: text(group, name)) }

    /// `dialer_hello` or `acceptor_hello`, as it was sent.
    func hello(_ name: String) throws -> FedJSONObject {
        guard case .string(let text) = values[name] else { throw Self.missing(name) }
        return try FedJSONObject(jsonData: Data(text.utf8))
    }

    func records(_ recording: Recording) throws -> [Record] {
        guard case .array(let rows) = values[recording.rawValue] else { throw Self.missing(recording.rawValue) }
        return try rows.map { row in
            guard case .object(let row) = row, case .string(let direction) = row["direction"],
                  ["dialer to acceptor", "acceptor to dialer"].contains(direction),
                  case .string(let carries) = row["carries"], ["hello", "call"].contains(carries),
                  case .string(let key) = row["key"], let key = Record.Key(rawValue: key),
                  case .integer(let nonce) = row["nonce"], case .string(let plaintext) = row["plaintext_hex"],
                  case .string(let wire) = row["record_hex"]
            else { throw Self.missing("record") }
            return try Record(fromDialer: direction == "dialer to acceptor", isHello: carries == "hello", key: key,
                              nonce: nonce, plaintext: Data(hex: plaintext), wire: Data(hex: wire))
        }
    }

    /// Every shape in `members.json` that a phone can meet. The cases `from`
    /// the dialer are for a computer: this library never accepts a session with
    /// an ordinary hello, so it has no code that reads an answer.
    static func offers() throws -> [Offer] {
        guard case .array(let rows) = try load("members.json")["cases"] else { throw missing("cases") }
        return try rows.compactMap { row in
            guard case .object(let row) = row, case .string(let name) = row["case"], case .string(let sender) = row["from"],
                  let value = row["link_kem"], case .string(let receiver) = row["receiver"]
            else { throw missing("case") }
            switch (sender, receiver) {
            case ("acceptor", "accepted"): return Offer(name: name, value: value, outcome: .accepted)
            case ("acceptor", "bye fed_limits_unsupported instead of the hello"):
                return Offer(name: name, value: value, outcome: .refused(byeCode: "fed_limits_unsupported"))
            case ("dialer", _): return nil
            default: throw missing("known outcome of \(name)")
            }
        }
    }

    /// The published computer, for a hello that carries `offer`. It opens the
    /// phone's answer with the published private key.
    func computer(for offer: Offer) throws -> LinkTestOffer {
        guard FedSystemLinkKEM.ifAvailable != nil else { throw XCTSkip("ML-KEM-768 needs macOS 26 and Swift 6.2") }
        let privateKey = try bytes("acceptor_ml_kem", "private_key_expanded_hex")
        var random = try bytes("acceptor_ml_kem", "r_A_hex")
        // The accepted cases have a random value of their own.
        if case .object(let members) = offer.value, case .string(let text) = members["r"],
           let own = FedAppAttestCodec.base64URLDecode(text), own.count == 32 { random = own }
        return LinkTestOffer(encapsulationKey: try bytes("acceptor_ml_kem", "ek_hex"), random: random,
                             decapsulate: { try LinkTestDecapsulation.sharedSecret(of: $0, privateKey: privateKey) })
    }
}

/// ML-KEM-768 decapsulation (FIPS 203, algorithms 15 and 18) with a private key
/// in the expanded form, which CryptoKit can't import. The published key has
/// only this form.
///
/// For tests only: it takes a different time for different secrets, and it
/// doesn't notice a damaged ciphertext.
enum LinkTestDecapsulation {
    private static let q = 3_329

    static func sharedSecret(of ciphertext: Data, privateKey: Data) throws -> SymmetricKey {
        let ciphertext = [UInt8](ciphertext), privateKey = [UInt8](privateKey)
        guard ciphertext.count == 1_088, privateKey.count == 2_400 else { throw FedNoiseError.invalidKeyLength }
        var sum = [Int](repeating: 0, count: 256)
        for part in 0..<3 {
            let secret = numbers(privateKey[(384 * part)..<(384 * (part + 1))], bits: 12)
            let u = transformed(numbers(ciphertext[(320 * part)..<(320 * (part + 1))], bits: 10).map { ($0 * q + 512) >> 10 })
            for pair in 0..<128 {
                let (a0, a1, b0, b1) = (secret[2 * pair], secret[2 * pair + 1], u[2 * pair], u[2 * pair + 1])
                let gamma = power(of: 17, 2 * reversed(pair) + 1)
                sum[2 * pair] = (sum[2 * pair] + a0 * b0 + a1 * b1 % q * gamma) % q
                sum[2 * pair + 1] = (sum[2 * pair + 1] + a0 * b1 + a1 * b0) % q
            }
        }
        let noise = transformedBack(sum)
        let v = numbers(ciphertext[960...], bits: 4).map { ($0 * q + 8) >> 4 }
        var message = Data(count: 32)
        for index in 0..<256 {
            let value = (v[index] - noise[index] + q) % q
            if (2 * value + q / 2) / q & 1 == 1 { message[index / 8] |= 1 << UInt8(index % 8) }
        }
        #if compiler(>=6.2)
        if #available(macOS 26.0, iOS 26.0, *) {
            // The last 64 bytes are the hash of the public key and a value that
            // is used only for a damaged ciphertext.
            return SymmetricKey(data: Data(SHA3_512.hash(data: message + privateKey[2_336..<2_368])).prefix(32))
        }
        #endif
        throw XCTSkip("SHA3-512 needs macOS 26 and Swift 6.2")
    }

    private static func numbers(_ bytes: ArraySlice<UInt8>, bits: Int) -> [Int] {
        var result: [Int] = []
        var buffer = 0, available = 0
        for byte in bytes {
            buffer |= Int(byte) << available
            available += 8
            while available >= bits {
                result.append(buffer & ((1 << bits) - 1))
                buffer >>= bits
                available -= bits
            }
        }
        return result
    }

    private static func reversed(_ index: Int) -> Int { (0..<7).reduce(0) { $0 << 1 | (index >> $1 & 1) } }
    private static func power(of base: Int, _ exponent: Int) -> Int { (0..<exponent).reduce(1) { value, _ in value * base % q } }

    /// The number-theoretic transform, FIPS 203 algorithm 9.
    private static func transformed(_ input: [Int]) -> [Int] {
        var values = input, index = 1, length = 128
        while length >= 2 {
            for start in stride(from: 0, to: 256, by: 2 * length) {
                let zeta = power(of: 17, reversed(index))
                index += 1
                for low in start..<(start + length) {
                    let product = zeta * values[low + length] % q
                    values[low + length] = (values[low] - product + q) % q
                    values[low] = (values[low] + product) % q
                }
            }
            length /= 2
        }
        return values
    }

    /// Its inverse, FIPS 203 algorithm 10.
    private static func transformedBack(_ input: [Int]) -> [Int] {
        var values = input, index = 127, length = 2
        while length <= 128 {
            for start in stride(from: 0, to: 256, by: 2 * length) {
                let zeta = power(of: 17, reversed(index))
                index -= 1
                for low in start..<(start + length) {
                    let first = values[low]
                    values[low] = (first + values[low + length]) % q
                    values[low + length] = zeta * (values[low + length] - first + q) % q
                }
            }
            length *= 2
        }
        return values.map { $0 * 3_303 % q }
    }
}
