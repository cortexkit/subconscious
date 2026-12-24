import CryptoKit
import Foundation
import OSLog

/// Whether a session has the quantum-safe exchange, and if not, why.
enum FedLinkProtection: Sendable, Equatable {
    case quantumSafe
    case notOffered
    case switchedOff
    case unsupportedHere

    /// For the log. It names the reason because the two sides can only tell
    /// from their logs which of them didn't take part.
    var logText: String {
        switch self {
        case .quantumSafe: return "with the quantum-safe exchange"
        case .notOffered: return "without the quantum-safe exchange: the computer didn't offer it"
        case .switchedOff: return "without the quantum-safe exchange: it's switched off in this app"
        case .unsupportedHere: return "without the quantum-safe exchange: this system can't do it"
        }
    }
}

/// A transport whose two keys can be replaced in the middle of a session.
/// Only a Noise session can do that; without one there is nothing to protect.
protocol FedLinkKeyChangingTransport: FedSessionByteTransport {
    /// Nil if the session doesn't know its handshake.
    var handshakeHash: Data? { get async }

    /// Sends `hello` under the present keys and changes both keys before
    /// anything else is sent, or a received message is decrypted.
    func sendHello(_ hello: FedSecretBytes, thenChangingKeysTo keys: FedLinkKeys) async throws
}

/// The computer's hello can't be answered with ours. The caller sends a `bye`
/// with `byeCode` in the hello's place, so the computer learns the reason, and
/// then reports `underlying`.
struct FedHelloRefused: Error {
    let underlying: any Error
    let byeCode: String

    init(underlying: any Error, byeCode: String) {
        self.underlying = underlying
        self.byeCode = byeCode
    }

    init(byeCode: String) {
        self.init(underlying: FedFailure.protocolViolation(byeCode: byeCode), byeCode: byeCode)
    }

    /// The code for a hello that could be read and has a content that we don't
    /// accept. Our own hello has already gone out then.
    static func byeCode(forContentError error: any Error) -> String {
        switch error {
        case FedFailure.protocolViolation(let code): return code
        case FedFailure.noCommonVersion: return "fed_version_unsupported"
        case is FedFrameError: return "fed_limits_unsupported"
        default: return "fed_internal"
        }
    }
}

/// The first frame of the computer.
struct FedPeerFirstFrame: Sendable {
    /// A `hello` or a `bye`. The fields of a hello aren't checked yet.
    let frame: FedFrame
    /// What came behind the frame in the same Noise message.
    let bytesBehind: Data
}

/// Reads the computer's hello from the decrypted stream, up to its end and no
/// further. What comes behind it can be under another key or belong to the
/// negotiated session, so this reader never interprets it.
struct FedPeerHelloReader {
    private var decoder: FedFrameStreamDecoder

    init() {
        decoder = FedFrameStreamDecoder(negotiationComplete: false)
        // A hello whose version or limits we don't like still gets our own
        // hello first, with the answer in it. So its fields are checked later.
        decoder.checksHelloFields = false
    }

    /// Takes the content of one Noise message and clears it. Returns nil while
    /// the frame isn't complete.
    mutating func append(_ bytes: inout Data) throws -> FedPeerFirstFrame? {
        defer { bytes.fedWipe() }
        let frame: FedFrame, rest: Data
        do {
            let read = try decoder.appendFirstFrame(bytes)
            guard let first = read.frame else { return nil }
            (frame, rest) = (first, read.rest)
        } catch FedFrameError.invalidHeaderField(let type, _) where FedRemotePairCodec.standaloneTypes.contains(type) {
            throw FedHelloRefused(underlying: FedFailure.protocolViolation(byeCode: "fed_bad_frame"),
                                  byeCode: "fed_protocol_violation")
        } catch {
            throw FedHelloRefused(underlying: error, byeCode: "fed_protocol_violation")
        }
        guard frame.knownType == .hello || frame.knownType == .bye else {
            throw FedHelloRefused(underlying: FedFailure.protocolViolation(byeCode: "fed_bad_frame"),
                                  byeCode: "fed_protocol_violation")
        }
        return FedPeerFirstFrame(frame: frame, bytesBehind: rest)
    }
}

/// What this side brings to the exchange. Ordinary, relayed and share sessions
/// all answer through it, so there is one place that decides.
struct FedLinkSupport: Sendable {
    var kem: (any FedLinkKEM)? = FedSystemLinkKEM.ifAvailable
    var entropy: any FedNoiseEntropy = SystemFedNoiseEntropy()
    var log: @Sendable (String) -> Void = { line in
        Logger(subsystem: "io.cortexkit.subcfed", category: "session").notice("\(line, privacy: .public)")
    }

    /// The answer to the offer in the computer's hello, or nil with the reason
    /// if this session goes on without the exchange.
    ///
    /// It never goes on without if the computer has offered and this side can
    /// do it: a broken offer throws, because a session that quietly falls back
    /// is what an attacker would want.
    func answer(
        to first: FedPeerFirstFrame, enabled: Bool, on transport: any FedSessionByteTransport
    ) async throws -> (answer: FedLinkAnswer?, protection: FedLinkProtection) {
        guard let offer = first.frame.header[FedLinkAnswer.member] else { return (nil, .notOffered) }
        guard enabled else { return (nil, .switchedOff) }
        guard let kem, let transport = transport as? any FedLinkKeyChangingTransport,
              let handshakeHash = await transport.handshakeHash
        else { return (nil, .unsupportedHere) }

        // The keys change at the end of a hello with an offer. Bytes behind it
        // in the same message would be under the old key.
        guard first.bytesBehind.isEmpty else { throw FedHelloRefused(byeCode: "fed_protocol_violation") }

        // `ct` belongs to the dialer. An acceptor that sends it has its role wrong.
        guard case .object(let members) = offer, members["ct"] == nil,
              case .string(let keyText) = members["ek"],
              let encapsulationKey = FedSecretBase64URL.decode(keyText, count: FedLinkKEMSizes.encapsulationKey),
              case .string(let randomText) = members["r"],
              let acceptorRandom = FedSecretBase64URL.decode(randomText, count: FedLinkKEMSizes.random)
        else { throw FedHelloRefused(byeCode: "fed_limits_unsupported") }

        let dialerRandom: FedSecretBytes
        do {
            var bytes = try entropy.randomBytes(count: FedLinkKEMSizes.random)
            dialerRandom = FedSecretBytes(taking: &bytes)
        } catch {
            throw FedHelloRefused(byeCode: "fed_internal")
        }
        guard dialerRandom.count == FedLinkKEMSizes.random else { throw FedHelloRefused(byeCode: "fed_internal") }

        // The encapsulation key is public, so an ordinary copy is fine.
        let publicKey = encapsulationKey.withUnsafeBytes { Data($0) }
        let ciphertext: Data, sharedSecret: SymmetricKey
        do {
            (ciphertext, sharedSecret) = try kem.encapsulate(to: publicKey)
        } catch {
            // The key has the right length and still isn't an ML-KEM key.
            throw FedHelloRefused(byeCode: "fed_limits_unsupported")
        }
        let keys = FedLinkKeySchedule.derive(
            handshakeHash: handshakeHash, sharedSecret: sharedSecret,
            acceptorRandom: acceptorRandom, dialerRandom: dialerRandom,
            encapsulationKey: publicKey, ciphertext: ciphertext
        )
        return (FedLinkAnswer(keys: keys, ciphertext: ciphertext, random: dialerRandom, transport: transport), .quantumSafe)
    }
}

/// Our part of the exchange, ready to go out in the hello.
struct FedLinkAnswer: Sendable {
    /// The member of both hellos that carries the exchange. Its random value is
    /// secret, so neither it nor a whole hello may appear in a log or an error.
    static let member = "link_kem"

    let keys: FedLinkKeys
    let ciphertext: Data
    let random: FedSecretBytes
    let transport: any FedLinkKeyChangingTransport

    /// Sends `hello` with the answer in it and changes the keys behind it.
    func send(_ hello: FedFrame) async throws {
        try await transport.sendHello(encode(hello), thenChangingKeysTo: keys)
    }

    /// Encodes the hello with a stand-in for the random value and then writes
    /// the real one over it in memory that is cleared. This way the value never
    /// becomes a `String`, which Swift can't overwrite.
    func encode(_ hello: FedFrame) throws -> FedSecretBytes {
        let standIn = String(repeating: "_", count: FedSecretBase64URL.textLength(byteCount: random.count))
        var fields = hello.header.dictionary
        fields[Self.member] = .object([
            "ct": .string(FedAppAttestCodec.base64URLEncode(ciphertext)),
            "r": .string(standIn),
        ])
        let bytes = try FedFrameCodec.encode(FedFrame(header: FedJSONObject(fields)), negotiationComplete: false)
        // Quotes inside a JSON string are escaped, so no other member, such as
        // the device's name, can contain this text.
        let opening = "\"r\":\""
        guard let found = bytes.range(of: Data("\(opening)\(standIn)\"".utf8)) else {
            throw FedFailure.framingViolation
        }
        let start = bytes.distance(from: bytes.startIndex, to: found.lowerBound) + opening.utf8.count
        return FedSecretBytes(count: bytes.count) { target in
            bytes.withUnsafeBytes { target.copyMemory(from: $0) }
            FedSecretBase64URL.encode(random, into: UnsafeMutableRawBufferPointer(rebasing: target[start...]))
        }
    }
}
