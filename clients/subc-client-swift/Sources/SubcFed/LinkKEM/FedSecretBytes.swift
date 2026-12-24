import Foundation

/// Bytes that are overwritten when nobody uses them any more.
///
/// `Data` can't promise that: it copies itself when it is shared and gives its
/// memory back as it is. This class owns one allocation, never hands it out,
/// and clears it before it is freed. The bytes don't change after `init`, so
/// tasks can share an instance.
final class FedSecretBytes: ContiguousBytes, @unchecked Sendable {
    let count: Int
    private let buffer: UnsafeMutableRawBufferPointer

    /// `fill` gets zeroed memory. If it throws, the memory is cleared as well.
    init(count: Int, fill: (UnsafeMutableRawBufferPointer) throws -> Void) rethrows {
        let buffer = UnsafeMutableRawBufferPointer.allocate(byteCount: count, alignment: 16)
        buffer.initializeMemory(as: UInt8.self, repeating: 0)
        do {
            try fill(buffer)
        } catch {
            Self.clearAndFree(buffer)
            throw error
        }
        self.count = count
        self.buffer = buffer
    }

    /// Takes over `bytes` and clears the caller's copy.
    convenience init(taking bytes: inout Data) {
        self.init(count: bytes.count) { target in
            bytes.withUnsafeBytes { target.copyMemory(from: $0) }
        }
        bytes.fedWipe()
    }

    deinit { Self.clearAndFree(buffer) }

    func withUnsafeBytes<R>(_ body: (UnsafeRawBufferPointer) throws -> R) rethrows -> R {
        try withExtendedLifetime(self) { try body(UnsafeRawBufferPointer(buffer)) }
    }

    private static func clearAndFree(_ buffer: UnsafeMutableRawBufferPointer) {
        if let start = buffer.baseAddress, buffer.count > 0 {
            // Unlike memset, memset_s isn't optimized away before a free.
            _ = memset_s(start, buffer.count, 0, buffer.count)
        }
        buffer.deallocate()
    }
}

extension Data {
    /// Overwrites these bytes where they lie. That reaches the original memory
    /// only while nobody else holds the same `Data`; otherwise Swift copies
    /// first and the other holder keeps the bytes.
    mutating func fedWipe() {
        resetBytes(in: startIndex..<endIndex)
    }
}

/// Base64url without padding, read and written without passing the bytes
/// through a `String` or `Data` of ours, which couldn't be cleared.
enum FedSecretBase64URL {
    private static let alphabet = Array("ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_".utf8)
    private static let values: [UInt8] = {
        var values = [UInt8](repeating: 0xff, count: 256)
        for (value, character) in alphabet.enumerated() { values[Int(character)] = UInt8(value) }
        return values
    }()

    static func textLength(byteCount: Int) -> Int { (byteCount * 8 + 5) / 6 }

    /// Nil unless `text` is the one canonical spelling of exactly `count`
    /// bytes: no padding, no other characters, and no bits left over that are
    /// set. Two spellings of one value would let the same hello look different.
    static func decode(_ text: String, count: Int) -> FedSecretBytes? {
        guard text.utf8.count == textLength(byteCount: count) else { return nil }
        struct NotCanonical: Error {}
        return try? FedSecretBytes(count: count) { target in
            var bits: UInt32 = 0
            var bitCount = 0
            var written = 0
            for character in text.utf8 {
                let value = values[Int(character)]
                guard value != 0xff else { throw NotCanonical() }
                bits = (bits << 6) | UInt32(value)
                bitCount += 6
                if bitCount >= 8 {
                    bitCount -= 8
                    target[written] = UInt8(truncatingIfNeeded: bits >> UInt32(bitCount))
                    written += 1
                    bits &= (1 << UInt32(bitCount)) - 1
                }
            }
            guard bits == 0 else { throw NotCanonical() }
        }
    }

    /// Writes the text of `secret` to the start of `target`, which must have
    /// room for `textLength(byteCount:)` characters.
    static func encode(_ secret: FedSecretBytes, into target: UnsafeMutableRawBufferPointer) {
        secret.withUnsafeBytes { source in
            var bits: UInt32 = 0
            var bitCount = 0
            var written = 0
            for byte in source {
                bits = (bits << 8) | UInt32(byte)
                bitCount += 8
                while bitCount >= 6 {
                    bitCount -= 6
                    target[written] = alphabet[Int((bits >> UInt32(bitCount)) & 0x3f)]
                    written += 1
                }
                bits &= (1 << UInt32(bitCount)) - 1
            }
            if bitCount > 0 {
                target[written] = alphabet[Int((bits << UInt32(6 - bitCount)) & 0x3f)]
            }
        }
    }
}
