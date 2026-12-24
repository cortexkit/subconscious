import Foundation
#if canImport(FoundationNetworking)
import FoundationNetworking
#endif

/// Production dial factory for the direct TCP rungs (LAN-direct and
/// public-direct) and the relay pipe rung.
///
/// Wiring per candidate: open the carrier (TCP byte stream for direct; the relay
/// pipe WebSocket for relay, bounded by the carrierConnect / webSocketUpgrade
/// stage deadlines) → run the Noise IK handshake as initiator against the
/// profile-pinned responder static key (bounded by the noiseHandshake deadline)
/// → adapt the record session into the engine's byte transport. The returned
/// engine is NOT yet established: `SubcFedClient` calls `engine.establish()`
/// itself so it can re-check, after the dial completes but before reporting the
/// session ready, that this attempt has not been superseded by a newer dial.
///
/// Dial-ownership rules (kept intact from Slice 1): a DIRECT candidate
/// (LAN/public) is dialed only by its initiator — a `.responder` role on a
/// direct candidate is refused `.notDialOwner`, because SubcFed has no glare
/// arbitration and exactly one side may open a direct candidate. A RELAY
/// candidate is dialed by BOTH roles: the relay_open/grant signaling already
/// happened upstream (the rendezvous client + dial ladder), so by the time the
/// factory sees a relay candidate the grant is minted and either side dials the
/// already-granted pipe — the carrier PoP authenticates this side regardless of
/// which side opened. This is the relay path the Slice-1
/// `unsupportedCandidateClass` refusal was holding open.
public struct FedNetworkDialFactory: FedCandidateDialFactory {
    public typealias Connect = @Sendable (_ host: String, _ port: UInt16) async throws -> any FedTCPByteStream
    /// Opens the relay pipe WebSocket for a relay candidate. Production upgrades
    /// `relay.relayURL` with the pipe token as the bearer credential; tests
    /// inject a scripted in-memory peer.
    public typealias RelayUpgrade = @Sendable (_ relay: FedRelayCandidate) async throws -> any FedWebSocketStream

    private let connect: Connect
    private let relayUpgrade: RelayUpgrade
    /// Nil stands for a system that can't do the quantum-safe exchange.
    var linkKEM: (any FedLinkKEM)? = FedSystemLinkKEM.ifAvailable

    public init() {
        self.connect = { host, port in
            try await FedNetworkByteStream.connect(host: host, port: port)
        }
        self.relayUpgrade = { relay in
            try await FedURLSessionWebSocketStream.connect(
                url: relay.relayURL,
                bearerToken: String(decoding: relay.pipeToken, as: UTF8.self),
                subprotocol: nil
            )
        }
    }

    /// Test seam: injects the socket-opening step (direct) and the relay-pipe
    /// upgrade (relay) while keeping the carrier, handshake, and session wiring
    /// identical to production.
    init(connect: @escaping Connect, relayUpgrade: @escaping RelayUpgrade) {
        self.connect = connect
        self.relayUpgrade = relayUpgrade
    }

    /// Test seam for the direct path only; relay uses the production upgrade.
    init(connect: @escaping Connect) {
        self.connect = connect
        self.relayUpgrade = { relay in
            try await FedURLSessionWebSocketStream.connect(
                url: relay.relayURL,
                bearerToken: String(decoding: relay.pipeToken, as: UTF8.self),
                subprotocol: nil
            )
        }
    }

    public func dial(
        candidate: FedPeerCandidate,
        context: FedDialAttemptContext
    ) async throws -> FedDialedSession {
        switch candidate {
        case .lanDirect(let lanCandidate):
            // Direct candidates keep the single-dialer rule: only the initiator
            // dials; a responder role has no direct dial to perform.
            guard context.initiationRole == .initiator else {
                throw FedFailure.notDialOwner
            }
            return try await dialDirect(host: lanCandidate.host, port: lanCandidate.port, context: context)
        case .publicDirect(let publicCandidate):
            // Same single-dialer rule as LAN-direct.
            guard context.initiationRole == .initiator else {
                throw FedFailure.notDialOwner
            }
            // The client already ran the full public-direct hygiene (including
            // peer verification) before choosing this candidate. The address
            // check is repeated here because this factory is public and can be
            // driven directly: a non-global or non-literal host must never reach
            // the socket.
            if let reason = FedPublicCandidateHygiene.addressRejection(host: publicCandidate.host) {
                throw FedFailure.candidateRejected(reason: reason)
            }
            return try await dialDirect(host: publicCandidate.host, port: publicCandidate.port, context: context)
        case .relay(let relayCandidate):
            // Both initiator (opened) and responder (redeemed) dial the granted
            // pipe; the carrier PoP authenticates this side either way.
            return try await dialRelay(relayCandidate, context: context)
        }
    }

    // MARK: - Direct TCP rung

    func raceDirect(
        _ candidates: [FedPeerCandidate], clock: any FedMonotonicClock, policy: FedDialPolicy,
        willConnect: @escaping @Sendable (FedPeerCandidate) async throws -> Void = { _ in }
    ) async throws -> FedDirectConnectResult {
        try await FedDirectConnectRace.run(candidates, clock: clock, timeout: policy.carrierConnect) { candidate in
            let endpoint: (String, UInt16)
            switch candidate {
            case .lanDirect(let lan): endpoint = (lan.host, lan.port)
            case .publicDirect(let address): endpoint = (address.host, address.port)
            case .relay: throw FedFailure.notDialOwner
            }
            try await willConnect(candidate)
            try Task.checkCancellation()
            return try await connect(endpoint.0, endpoint.1)
        }
    }

    // Share sessions reuse the established direct carrier and Noise IK stack,
    // but never create an ordinary engine or open its lifetime-locked store.
    func dialShare(carrier: FedTCPRecordCarrier, privateKey: Data, responderKey: Data,
                   clock: any FedMonotonicClock, policy: FedDialPolicy,
                   entropy: any FedNoiseEntropy) async throws -> any FedSessionByteTransport {
        do {
            try Task.checkCancellation()
            let initiator = try FedNoiseIKInitiator(staticKey: FedNoiseKeyPair(privateKey: privateKey),
                                                   pinnedResponderStatic: responderKey)
            let session = try await initiator.establish(on: carrier, clock: clock, timeout: policy.noiseHandshake, entropy: entropy)
            return FedNoiseSessionByteTransport(session: session)
        } catch {
            await carrier.close()
            throw error
        }
    }

    /// The same factory, except that every stream it opens belongs to `socket`,
    /// which can close the stream before the caller holds a carrier for it.
    func opening(in socket: FedPairingSocket) -> FedNetworkDialFactory {
        let connect = self.connect, relayUpgrade = self.relayUpgrade
        return FedNetworkDialFactory(connect: { host, port in
            try await socket.open({ try await connect(host, port) }, close: { await $0.close() })
        }, relayUpgrade: { relay in
            try await socket.open({ try await relayUpgrade(relay) }, close: { await $0.close() })
        })
    }

    /// The handshake of a pairing by code, the same on a direct carrier and on a
    /// relay pipe. Closes the carrier if it fails.
    func shakePairingHands(
        on carrier: any FedNoiseMessageCarrier, qr: FedPairingQR, staticKey: FedNoiseKeyPair,
        clock: any FedMonotonicClock, policy: FedDialPolicy, entropy: any FedNoiseEntropy
    ) async throws -> (session: FedNoiseRecordSession, handshakeHash: Data) {
        let initiator = try FedNoiseIKpsk1Initiator(
            staticKey: staticKey, responderStatic: qr.computerStaticPublicKey,
            psk: FedPairingCrypto.derivePSK(secret: qr.secret, computerStaticPublicKey: qr.computerStaticPublicKey)
        )
        let session = try await initiator.establish(
            on: carrier, clock: clock, timeout: policy.noiseHandshake, entropy: entropy
        )
        return (session, initiator.handshakeHash)
    }

    func openPairingTCP(host: String, port: UInt16, clock: any FedMonotonicClock,
                        policy: FedDialPolicy) async throws -> FedTCPRecordCarrier {
        let connect = self.connect
        return try await FedTCPRecordCarrier.establish(clock: clock, timeout: policy.carrierConnect) {
            try await connect(host, port)
        }
    }

    private func dialDirect(host: String, port: UInt16, context: FedDialAttemptContext) async throws -> FedDialedSession {
        let initiator = try makeDirectInitiator(context)
        let connect = self.connect
        let carrier = try await FedTCPRecordCarrier.establish(
            clock: context.clock,
            timeout: context.dialPolicy.duration(for: .carrierConnect)
        ) {
            try await connect(host, port)
        }

        return try await finishHandshake(initiator: initiator, carrier: carrier, context: context)
    }

    func dialDirect(carrier: FedTCPRecordCarrier, context: FedDialAttemptContext) async throws -> FedDialedSession {
        do {
            try Task.checkCancellation()
            let initiator = try makeDirectInitiator(context)
            return try await finishHandshake(initiator: initiator, carrier: carrier, context: context)
        } catch {
            await carrier.close()
            throw error
        }
    }

    private func makeDirectInitiator(_ context: FedDialAttemptContext) throws -> FedNoiseIKInitiator {
        try FedNoiseIKInitiator(staticKey: FedNoiseKeyPair(privateKey: context.localPrivateKey),
                                pinnedResponderStatic: context.responderStaticPublicKey)
    }

    // MARK: - Relay pipe rung

    private func dialRelay(_ relay: FedRelayCandidate, context: FedDialAttemptContext) async throws -> FedDialedSession {
        let staticKey = try FedNoiseKeyPair(privateKey: context.localPrivateKey)
        // The relay PoP answers the relay challenge with the companion Ed25519
        // key; a profile without it cannot redeem a relay pipe.
        guard let companionKey = context.companionSigningPrivateKey else {
            throw FedFailure.invalidProfile(field: "companionSigningPrivateKey")
        }
        let carrier = try await openPairingRelay(relay, staticKey: staticKey, companionKey: companionKey,
                                                clock: context.clock, policy: context.dialPolicy,
                                                progress: context.progress)

        let initiator = try FedNoiseIKInitiator(
            staticKey: staticKey,
            pinnedResponderStatic: context.responderStaticPublicKey
        )
        return try await finishHandshake(initiator: initiator, carrier: carrier, context: context)
    }

    func openPairingRelay(_ relay: FedRelayCandidate, staticKey: FedNoiseKeyPair, companionKey: Data,
                          clock: any FedMonotonicClock, policy: FedDialPolicy,
                          progress: FedDialProgress? = nil) async throws -> FedRelayRecordCarrier {
        var material = try FedRelayMaterial(
            relayURL: relay.relayURL,
            pipeToken: relay.pipeToken,
            accountID: relay.accountID,
            pipeID: relay.pipeID,
            side: relay.side,
            tokenVersion: relay.tokenVersion,
            x25519Key: staticKey,
            ed25519PrivateKey: companionKey
        )
        material.accountBinding = relay.accountBinding

        let upgrade = self.relayUpgrade
        // The upgrade and proof exchange each get a fresh relay budget. Waiting
        // for the peer is separate because its arrival does not depend on this dial.
        return try await FedRelayRecordCarrier.establish(
            material: material,
            clock: clock,
            deadlines: FedStageDeadlinePolicy(webSocketUpgrade: policy.relayConnect,
                                               relayAuthentication: policy.relayConnect),
            barrierTimeout: relay.peerBarrierTimeout,
            barrierDeadlineEpochMs: relay.peerBarrierDeadlineEpochMs,
            progress: progress,
            upgrade: { try await upgrade(relay) }
        )
    }

    // MARK: - Shared Noise + session wiring

    /// Run the Noise IK handshake over an established carrier and wrap the result
    /// in the session engine. On any handshake failure, establish(on:) closes the
    /// carrier itself and throws the already-classified error.
    private func finishHandshake(
        initiator: FedNoiseIKInitiator,
        carrier: any FedNoiseMessageCarrier,
        context: FedDialAttemptContext
    ) async throws -> FedDialedSession {
        let session = try await initiator.establish(
            on: carrier,
            clock: context.clock,
            timeout: context.dialPolicy.duration(for: .noiseHandshake),
            entropy: context.entropy
        )

        let transport = FedNoiseSessionByteTransport(session: session)
        var deps = FedSessionEngine.Dependencies(
            transport: transport,
            store: context.stateStore,
            clock: context.clock,
            localPublicKey: context.localPublicKey,
            responderStaticPublicKey: context.responderStaticPublicKey,
            helloPolicy: context.helloPolicy,
            connectionAttemptID: context.attemptID,
            handshakeHash: initiator.handshakeHash,
            appAttestProvider: context.appAttestProvider
        )
        deps.link.kem = linkKEM
        deps.link.entropy = context.entropy
        return FedDialedSession(engine: FedSessionEngine(deps: deps), transport: transport)
    }
}
