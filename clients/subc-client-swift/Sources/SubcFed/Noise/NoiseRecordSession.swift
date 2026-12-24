import CryptoKit
import Foundation

public protocol FedNoiseMessageCarrier: Sendable {
    func sendNoiseMessage(_ message: Data) async throws
    func receiveNoiseMessage() async throws -> Data
    func close() async
}

protocol FedBufferedNoiseMessageCarrier: FedNoiseMessageCarrier {
    /// Only records already decoded by the carrier; never performs a read.
    func takeBufferedNoiseMessage() async -> Data?
}

struct FedNoiseTransportMaterial: Sendable {
    let sendKey: Data
    let receiveKey: Data
}

final class FedNoiseTransportHandoff {
    private let lock = NSLock()
    private var material: FedNoiseTransportMaterial?

    init(material: FedNoiseTransportMaterial) {
        self.material = material
    }

    func take() throws -> FedNoiseTransportMaterial {
        lock.lock()
        defer { lock.unlock() }
        guard let material else { throw FedNoiseError.transportClosed }
        self.material = nil
        return material
    }
}

public actor FedNoiseRecordSession {
    public static let rekeyMessageCount: UInt64 = 1 << 32
    public static let hardBackstopNonce: UInt64 = 1 << 48

    /// Outer records stay at or below `maximumNoiseMessageLength`; a logical fed
    /// frame may span many records. `FedNoiseChaChaPoly.seal` appends its
    /// authentication tag to the plaintext, so this is the record ceiling minus
    /// that source-of-truth tag length rather than a second wire-size literal.
    static let maximumPlaintextPerRecord =
        Int(FedOuterRecordCodec.maximumNoiseMessageLength) - FedNoiseChaChaPoly.authenticationTagLength

    private let carrier: any FedNoiseMessageCarrier
    private let transport: FedNoiseTransport
    /// The hash of the handshake that made this session, if the caller knows it.
    let handshakeHash: Data?
    private var closed = false
    // Actor-isolated methods can be reentered while a carrier await is suspended.
    // Hold direction ownership across those awaits so records cannot overtake a
    // nonce or split a logical frame.
    private var sending = false
    private var receiving = false
    private var sendWaiters: [CheckedContinuation<Void, Error>] = []
    private var receiveWaiters: [CheckedContinuation<Void, Error>] = []

    init(
        transportMaterial: FedNoiseTransportMaterial,
        carrier: any FedNoiseMessageCarrier,
        nextSendNonce: UInt64 = 0,
        nextReceiveNonce: UInt64 = 0,
        handshakeHash: Data? = nil
    ) throws {
        self.handshakeHash = handshakeHash
        self.transport = try FedNoiseTransport(
            material: transportMaterial,
            nextSendNonce: nextSendNonce,
            nextReceiveNonce: nextReceiveNonce
        )
        self.carrier = carrier
    }

    public var needsRekey: Bool { transport.rekeyRequired }
    public var isClosed: Bool { closed || transport.isClosed }
    public var nextSendNonce: UInt64 { transport.nextSendNonce }
    public var nextReceiveNonce: UInt64 { transport.nextReceiveNonce }

    /// Encrypts one logical fed payload into one or more bounded outer records.
    ///
    /// Logical fed frames are unbounded at this layer and can be larger than an
    /// outer Noise record. Split before encryption because every encrypted record
    /// also carries an AEAD tag and must fit the carrier's record ceiling. If the
    /// hard nonce backstop closes the transport before every chunk is written, this
    /// method closes the carrier and throws: the partial frame cannot continue on a
    /// replacement session because the peer's frame assembler would reject it.
    public func sendTransportPayload(_ plaintext: Data) async throws {
        try await sendTransportPayload(plaintext, didWrite: {})
    }

    func sendTransportPayload(_ plaintext: Data, didWrite: @Sendable () -> Void) async throws {
        try await sendRecords(byteCount: plaintext.count, chunk: { plaintext.subdata(in: $0) }, didWrite: didWrite)
    }

    /// Sends `plaintext` under the present keys and changes both keys behind
    /// it: the next record in either direction is under the new ones. The
    /// nonces go on.
    ///
    /// Both directions are held until then. Another sender could otherwise slip
    /// a record under the old key behind this one, and a reader could decrypt
    /// the peer's first record under the new key with the old one.
    func sendTransportPayload(_ plaintext: FedSecretBytes, thenChangingKeysTo keys: FedLinkKeys) async throws {
        guard !receiving else {
            // That read could decrypt under either key, depending on timing,
            // and waiting for it would wait for a peer that waits for us.
            await close()
            throw FedNoiseError.handshakeState
        }
        receiving = true
        defer { releaseReceiving() }
        try await sendRecords(byteCount: plaintext.count, wipingChunks: true, chunk: { range in
            plaintext.withUnsafeBytes { Data($0[range]) }
        }, didWrite: {
            transport.changeKeys(send: keys.dialerToAcceptor, receive: keys.acceptorToDialer)
        })
    }

    /// Replaces both keys between two records. For a peer that has read our
    /// hello and written its own.
    func changeKeys(send: SymmetricKey, receive: SymmetricKey) {
        transport.changeKeys(send: send, receive: receive)
    }

    private func sendRecords(
        byteCount: Int, wipingChunks: Bool = false, chunk: (Range<Int>) -> Data, didWrite: () -> Void
    ) async throws {
        guard !closed else { throw FedNoiseError.transportClosed }
        if sending {
            try await withCheckedThrowingContinuation { sendWaiters.append($0) }
        } else {
            sending = true
        }
        defer {
            if !sendWaiters.isEmpty { sendWaiters.removeFirst().resume() }
            else { sending = false }
        }
        try Task.checkCancellation()
        guard !closed else { throw FedNoiseError.transportClosed }
        let chunkCount = max(1, (byteCount + Self.maximumPlaintextPerRecord - 1)
            / Self.maximumPlaintextPerRecord)

        for chunkIndex in 0..<chunkCount {
            if Task.isCancelled {
                await close()
                throw CancellationError()
            }
            guard !closed else { throw FedNoiseError.transportClosed }
            let lowerBound = chunkIndex * Self.maximumPlaintextPerRecord
            let upperBound = min(lowerBound + Self.maximumPlaintextPerRecord, byteCount)
            var plaintext = chunk(lowerBound..<upperBound)
            let ciphertext: Data
            do {
                defer { if wipingChunks { plaintext.fedWipe() } }
                ciphertext = try transport.encrypt(plaintext)
            } catch {
                await close()
                throw error
            }
            do {
                try await carrier.sendNoiseMessage(ciphertext)
                guard !closed else { throw FedNoiseError.transportClosed }
            } catch {
                await close()
                throw error
            }
            if transport.isClosed {
                await close()
                if chunkIndex + 1 < chunkCount {
                    throw FedNoiseError.transportClosed
                }
            }
        }
        didWrite()
    }

    /// Authentication is deliberately completed before invoking the parser. A
    /// failed tag, stale nonce, or replay therefore contributes zero bytes to
    /// fed framing or application parsing.
    public func receiveTransportPayload() async throws -> Data {
        try await receiveTransportPayload(observing: { _ in () }).0
    }

    func takeBufferedTransportPayload() async throws -> Data? {
        guard !closed, !receiving, let buffered = carrier as? any FedBufferedNoiseMessageCarrier else { return nil }
        receiving = true
        defer { releaseReceiving() }
        do {
            guard let ciphertext = await buffered.takeBufferedNoiseMessage() else { return nil }
            guard !closed else { throw FedNoiseError.transportClosed }
            let plaintext = try transport.decrypt(ciphertext)
            if transport.isClosed { await close() }
            return plaintext
        } catch {
            await close()
            throw error
        }
    }

    func receiveTransportPayload<State: Sendable>(observing read: @Sendable (Data) -> State) async throws -> (Data, State) {
        try await acquireReceiving()
        defer { releaseReceiving() }
        try Task.checkCancellation()
        guard !closed else { throw FedNoiseError.transportClosed }
        do {
            let ciphertext = try await carrier.receiveNoiseMessage()
            try Task.checkCancellation()
            guard !closed else { throw FedNoiseError.transportClosed }
            let plaintext = try transport.decrypt(ciphertext)
            let state = read(plaintext)
            if transport.isClosed {
                await close()
            }
            return (plaintext, state)
        } catch {
            await close()
            throw error
        }
    }

    private func acquireReceiving() async throws {
        guard !closed else { throw FedNoiseError.transportClosed }
        if receiving {
            try await withCheckedThrowingContinuation { receiveWaiters.append($0) }
        } else {
            receiving = true
        }
    }

    private func releaseReceiving() {
        if !receiveWaiters.isEmpty { receiveWaiters.removeFirst().resume() }
        else { receiving = false }
    }

    public func receiveTransportPayload(
        parse: @escaping @Sendable (Data) async throws -> Void
    ) async throws {
        let plaintext = try await receiveTransportPayload()
        try await parse(plaintext)
    }

    public func close() async {
        guard !closed else { return }
        closed = true
        for waiter in sendWaiters { waiter.resume(throwing: FedNoiseError.transportClosed) }
        sendWaiters.removeAll()
        for waiter in receiveWaiters { waiter.resume(throwing: FedNoiseError.transportClosed) }
        receiveWaiters.removeAll()
        await carrier.close()
    }
}

private final class FedNoiseTransport {
    private var sendKey: SymmetricKey
    private var receiveKey: SymmetricKey
    private(set) var nextSendNonce: UInt64
    private(set) var nextReceiveNonce: UInt64
    private(set) var isClosed = false
    private(set) var rekeyRequired: Bool

    init(
        material: FedNoiseTransportMaterial,
        nextSendNonce: UInt64 = 0,
        nextReceiveNonce: UInt64 = 0
    ) throws {
        guard material.sendKey.count == 32, material.receiveKey.count == 32 else {
            throw FedNoiseError.invalidKeyLength
        }
        self.sendKey = SymmetricKey(data: material.sendKey)
        self.receiveKey = SymmetricKey(data: material.receiveKey)
        self.nextSendNonce = nextSendNonce
        self.nextReceiveNonce = nextReceiveNonce
        self.rekeyRequired = max(nextSendNonce, nextReceiveNonce) >= FedNoiseRecordSession.rekeyMessageCount
    }

    /// Keeps the nonces, because the limits for a rotation count the messages
    /// of the whole session.
    func changeKeys(send: SymmetricKey, receive: SymmetricKey) {
        sendKey = send
        receiveKey = receive
    }

    func encrypt(_ plaintext: Data) throws -> Data {
        guard !isClosed else { throw FedNoiseError.transportClosed }
        guard nextSendNonce <= FedNoiseRecordSession.hardBackstopNonce else {
            isClosed = true
            throw FedNoiseError.hardBackstop
        }
        let ciphertext = try FedNoiseChaChaPoly.seal(
            plaintext,
            key: sendKey,
            nonce: nextSendNonce,
            authenticatedData: Data()
        )
        nextSendNonce += 1
        if nextSendNonce >= FedNoiseRecordSession.rekeyMessageCount {
            rekeyRequired = true
        }
        if nextSendNonce > FedNoiseRecordSession.hardBackstopNonce {
            isClosed = true
        }
        return ciphertext
    }

    func decrypt(_ ciphertext: Data) throws -> Data {
        guard !isClosed else { throw FedNoiseError.transportClosed }
        guard nextReceiveNonce <= FedNoiseRecordSession.hardBackstopNonce else {
            isClosed = true
            throw FedNoiseError.hardBackstop
        }
        let plaintext = try FedNoiseChaChaPoly.open(
            ciphertext,
            key: receiveKey,
            nonce: nextReceiveNonce,
            authenticatedData: Data()
        )
        nextReceiveNonce += 1
        if nextReceiveNonce >= FedNoiseRecordSession.rekeyMessageCount {
            rekeyRequired = true
        }
        if nextReceiveNonce > FedNoiseRecordSession.hardBackstopNonce {
            isClosed = true
        }
        return plaintext
    }
}

extension FedTCPRecordCarrier: FedBufferedNoiseMessageCarrier {}
extension FedWebSocketRecordCarrier: FedNoiseMessageCarrier {}
extension FedRelayRecordCarrier: FedNoiseMessageCarrier {}
