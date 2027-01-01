import CoreFoundation
import Foundation

// Consumer-side channel-0 control RPC + session data/stream plane over one
// authenticated transport. This client is synchronous, but every route identity
// still carries the full wire generation and connection token.

public struct CatalogEventDeclaration {
    public let name: String
    public let version: UInt32
    public let headers: [String]
    public let summary: String?
    /// Publisher-owned JSON Schema describing the body served by events_get.
    public let bodySchema: [String: Any]?
}

public struct CatalogRichUiDescriptor {
    public let schema: String
    public let manifestDigest: String
    public let bytes: UInt64
    public let chunks: UInt32
}

public struct CatalogOperationGroup {
    public let title: String
    public let description: String?
    public let operations: [String]
}

public struct CatalogEntry {
    public let moduleId: String
    /// Lifecycle state; future values are kept as strings, and older daemons omit it.
    public let state: String?
    /// Settings-file enabled value, independent of runtime state; absence is unknown.
    public let configuredEnabled: Bool?
    /// Whether the module accepts new route binds. Older daemons default to ready.
    public let ready: Bool
    /// Whether the module is running. Older daemons omit `state` and list only connected modules.
    public var isRunning: Bool { state == nil || state == "running" }
    /// Module-declared name; apps fall back to moduleId when absent.
    public let displayName: String?
    /// The module's own name; apps fall back to moduleId when absent.
    public let moduleName: String?
    /// Module-declared Lucide icon name; apps fall back to a generic icon.
    public let icon: String?
    public let roles: [String]
    public let controlOps: [String]
    /// Module-declared titles; apps fall back to the operation name when absent.
    public let operationTitles: [String: String]?
    /// Module-declared groups, keyed by group id.
    public let operationGroups: [String: CatalogOperationGroup]?
    /// Module-declared dependencies, keyed by management operation name.
    public let operationRequires: [String: [String]]?
    /// Deferred-operation declarations mirrored from the provider manifest.
    public let operationDeferral: [String: Bool]?
    public let events: [CatalogEventDeclaration]?
    public let richUi: CatalogRichUiDescriptor?
    /// Raw per-role JSON declarations; each role owns its entry's schema.
    public let roleDeclarations: Any?
    public let nonceVerified: Bool?
    /// Active-spawn discovery metadata, never evidence for authorization.
    public let incarnation: String?
    public let spawn: UInt64?
    public let firstParty: Bool?
    public let origin: CatalogOrigin?
    public let requestedDeclarationsDigest: String?
    public let approvedDeclarationsDigest: String?
    /// Provider-owned JSON entries returned by a filtered catalog read.
    public let approvedDeclarations: [String: Any]?
    public let requestedDeclarations: [String: Any]?
}

/// The module list with what it says about modules that aren't in it.
public struct CatalogSnapshot {
    /// The catalog generation, comparable with `catalogWatch` values.
    public let generation: UInt64
    public let modules: [CatalogEntry]
    /// What it means that a module isn't in `modules`. `true`: it isn't set up
    /// on this computer. `false`: the daemon is still adding or removing
    /// modules, so ask again after the next `catalogWatch` value. `nil`: an
    /// older daemon doesn't say. Never treat the last two as "not set up".
    public let catalogComplete: Bool?
}

/// One decoded subscribe-stream control event (the chat-renderable unit).
public struct SessionEvent {
    public let walSeq: UInt64
    public let subIndex: UInt32
    public let type: String
    public let text: String?
    /// The run that a `run_started` or `run_finished` event names.
    public let runId: String?
    /// On `run_started`: the queued prompt that the run answers.
    let submissionId: String?
    public let errorClass: String?
    public let errorStatus: Int?
    public let finishReason: String?
    /// Durable CONTROL units carry cursors; lossy DISPLAY events do not.
    public let isControl: Bool
}

/// A durable resubscribe position: replay strictly AFTER this (wal_seq, sub_index).
public typealias SubscribeCursor = (walSeq: UInt64, subIndex: UInt32)

/// Maximum time for the optional connect-time capability exchange.
public let CAPABILITY_PROBE_TIMEOUT: TimeInterval = 2

public struct SubcError: Error {
    public let message: String
    public let code: String?
    public let closeReason: RouteCloseReason?
    /// The complete JSON `detail` member from the service, including any causes.
    public fileprivate(set) var detail: Data?
    /// The daemon's verdict on whether a refused target will come back; nil when
    /// the refusal doesn't say.
    public fileprivate(set) var expectedBack: Bool?
    public var routeOpenMayRetry: Bool { isRouteOpenRetryable(code) && expectedBack != false }
    public init(message: String) { self.init(message: message, code: nil) }
    public init(message: String, code: String?, closeReason: RouteCloseReason? = nil) {
        self.message = message
        self.code = code
        self.closeReason = closeReason
    }
}

public enum ClientLocalError: Error, Equatable, CustomStringConvertible {
    case staleConnectionToken
    case routeNotLive(channel: UInt16, epoch: UInt32)
    case illegalAdmissionClass(AdmissionClass, FrameType)
    case correlationExhausted

    public var description: String {
        switch self {
        case .staleConnectionToken:
            "route handle belongs to a different connection"
        case let .routeNotLive(channel, epoch):
            "route handle is not live: channel=\(channel), epoch=\(epoch)"
        case let .illegalAdmissionClass(admissionClass, frameType):
            "admission class \(admissionClass) is illegal for frame type \(frameType)"
        case .correlationExhausted:
            "connection correlation space is exhausted"
        }
    }
}

final class ConnectionToken: @unchecked Sendable {}

/// Immutable route identity. The connection token is intentionally opaque and
/// never appears on the wire; it prevents a pre-reconnect handle from acting on
/// a later socket that happens to reuse the same channel and epoch numbers.
public struct RouteHandle: Hashable, Sendable {
    public let channel: UInt16
    public let epoch: UInt32
    public let target: RouteOpenTarget?
    fileprivate let connectionToken: ConnectionToken

    init(channel: UInt16, epoch: UInt32, connectionToken: ConnectionToken, target: RouteOpenTarget? = nil) {
        self.channel = channel
        self.epoch = epoch
        self.connectionToken = connectionToken
        self.target = target
    }

    public static func == (lhs: RouteHandle, rhs: RouteHandle) -> Bool {
        lhs.channel == rhs.channel
            && lhs.epoch == rhs.epoch
            && lhs.connectionToken === rhs.connectionToken
    }

    public func hash(into hasher: inout Hasher) {
        hasher.combine(channel)
        hasher.combine(epoch)
        hasher.combine(ObjectIdentifier(connectionToken))
    }
}

private struct InFlightKey: Hashable {
    let channel: UInt16
    let epoch: UInt32
    let corr: UInt64
}

private struct RequestIngress {
    struct Goodbye {
        let deadline: TimeInterval
        let error: SubcError
    }

    var answered: Set<InFlightKey> = []
    var goodbyes: [InFlightKey: Goodbye] = [:]
}

private enum BudgetedOperation {
    case routeOpen
    case call
}

/// A single-caller synchronous client. This non-Sendable class is not safe for
/// concurrent callers; each request reads through RESPONSE, ERROR or STREAM_END.
public final class SubcClient {
    private let transport: Transport
    private let timeout: Duration?
    private let connectionToken = ConnectionToken()
    private var liveEpochs: [UInt16: UInt32] = [:]
    private var nextCorr: UInt64
    private var corrExhausted = false
    private var inFlight: Set<InFlightKey> = []
    private var abandonedRouteOpens: Set<UInt64> = []
    private var busyRoutes: Set<UInt16> = []
    private var serverCapabilities: Set<String> = []
    private var routeEndReasons: [UInt16: (epoch: UInt32, reason: RouteCloseReason)] = [:]
    private let busyNow: () -> TimeInterval
    private let busySleep: (TimeInterval) throws -> Void
    private let busyRandom: () -> Double
    public private(set) var droppedIngressFrames: UInt64 = 0

    init(
        transport: Transport, nextCorr: UInt64 = 1, timeout: Duration? = nil,
        busyNow: @escaping () -> TimeInterval = { ProcessInfo.processInfo.systemUptime },
        busySleep: @escaping (TimeInterval) throws -> Void = { Thread.sleep(forTimeInterval: $0) },
        busyRandom: @escaping () -> Double = { Double.random(in: 0..<1) }
    ) {
        self.transport = transport
        self.timeout = timeout
        self.nextCorr = nextCorr == 0 ? 1 : nextCorr
        self.busyNow = busyNow
        self.busySleep = busySleep
        self.busyRandom = busyRandom
    }

    /// Read the connection file, connect to the first endpoint, run the HMAC
    /// handshake, and return a ready consumer client.
    public static func connect(connectionFilePath: String) throws -> SubcClient {
        try connect(connectionFilePath: connectionFilePath, options: ConnectOptions())
    }

    public static func connect(connectionFilePath: String, options: ConnectOptions) throws -> SubcClient {
        try connect(connectionFilePath: connectionFilePath, options: options, readConnection: readConnectionFile)
    }

    static func connect(
        connectionFilePath: String, options: ConnectOptions, readConnection: (String) throws -> ConnectionInfo
    ) throws -> SubcClient {
        let conn = try readConnection(connectionFilePath)
        guard let endpoint = conn.endpoints.first else {
            throw SubcError(message: "connection file has no endpoints")
        }
        let deadline = options.timeout.map(socketDeadline(after:))
        let address = try NumericSocketAddress(host: endpoint.host, port: endpoint.port, requireLocal: options.requireLocalEndpoint)
        do {
            let transport = try POSIXTransport(address: address, deadline: deadline)
            var ready = false
            defer { if !ready { transport.close() } }
            try authenticateClient(transport, conn)
            let client = connected(transport: transport, timeout: options.timeout)
            try transport.checkOperationDeadline()
            try transport.endOperation()
            ready = true
            return client
        } catch is SocketDeadlineElapsed {
            throw SubcTimeoutError.connect
        }
    }

    // Capability discovery is advisory: a refused or unreadable describe reply
    // must not prevent a connection to an older daemon.
    static func connected(transport: Transport, timeout: Duration? = nil) -> SubcClient {
        let client = SubcClient(transport: transport, timeout: timeout)
        let probeTransport = transport as? CapabilityProbeTransport
        probeTransport?.capabilityProbeDeadline = ProcessInfo.processInfo.systemUptime + CAPABILITY_PROBE_TIMEOUT
        defer { probeTransport?.capabilityProbeDeadline = nil }
        if let body = try? JSONSerialization.data(withJSONObject: ["op": "server.describe"]),
           let reply = try? client.performControlRequest(body: body, admissionClass: .normal),
           let object = (try? JSONSerialization.jsonObject(with: reply)) as? [String: Any],
           let capabilities = object["capabilities"] as? [String] {
            client.serverCapabilities = Set(capabilities)
        }
        return client
    }

    private func withDeadline<T>(_ operation: BudgetedOperation, _ run: () throws -> T) throws -> T {
        guard let timeout, let socket = transport as? POSIXTransport else { return try run() }
        socket.beginOperation(until: socketDeadline(after: timeout))
        // After a failure, its own error is the one to report.
        defer { try? socket.endOperation() }
        do {
            try socket.checkOperationDeadline()
            let result = try run()
            try socket.endOperation()
            return result
        } catch is SocketDeadlineElapsed {
            let wroteBytes = socket.wroteDuringOperation
            close()
            switch operation {
            case .routeOpen: throw SubcTimeoutError.routeOpen
            case .call: throw wroteBytes ? SubcTimeoutError.callOutcomeUnknown : SubcTimeoutError.callNotSent
            }
        }
    }

    /// List modules subc knows about (channel-0 catalog.list).
    public func catalogList(admissionClass: AdmissionClass = .normal) throws -> [CatalogEntry] {
        try catalogList(moduleId: nil, admissionClass: admissionClass)
    }

    /// Narrow discovery to one module, including its provider declarations.
    public func catalogList(moduleId: String?, admissionClass: AdmissionClass = .normal) throws -> [CatalogEntry] {
        let reply = try readCatalog(moduleId: moduleId, admissionClass: admissionClass)
        return try catalogEntries(reply["modules"] as? [[String: Any]] ?? [])
    }

    /// Read the catalog, optionally narrowed to one module, with its completeness.
    public func catalogSnapshot(
        moduleId: String? = nil, admissionClass: AdmissionClass = .normal
    ) throws -> CatalogSnapshot {
        let reply = try readCatalog(moduleId: moduleId, admissionClass: admissionClass)
        // An unreadable list must not pass for an empty one.
        guard let modules = reply["modules"] as? [[String: Any]] else {
            throw SubcError(message: "malformed catalog.list reply")
        }
        return CatalogSnapshot(
            generation: try wireUnsignedInteger(reply["generation"], field: "generation"),
            modules: try catalogEntries(modules),
            catalogComplete: wireBoolean(reply["catalog_complete"])
        )
    }

    private func readCatalog(moduleId: String?, admissionClass: AdmissionClass) throws -> [String: Any] {
        var payload: [String: Any] = ["op": "catalog.list"]
        if let moduleId { payload["module_id"] = moduleId }
        let body = try JSONSerialization.data(withJSONObject: payload)
        let reply = try controlRequest(body: body, admissionClass: admissionClass)
        guard let obj = try JSONSerialization.jsonObject(with: reply) as? [String: Any] else {
            throw SubcError(message: "catalog.list reply was not a JSON object")
        }
        return obj
    }

    private func catalogEntries(_ modules: [[String: Any]]) throws -> [CatalogEntry] {
        try modules.map { module in
            try CatalogEntry(
                moduleId: module["module_id"] as? String ?? "?",
                state: module["state"] as? String,
                configuredEnabled: wireBoolean(module["configured_enabled"]),
                ready: wireBoolean(module["ready"]) ?? true,
                displayName: module["display_name"] as? String,
                moduleName: module["module_name"] as? String,
                icon: module["icon"] as? String,
                roles: rolesOf(module["roles"]),
                controlOps: module["control_ops"] as? [String] ?? [],
                operationTitles: module["operation_titles"] as? [String: String],
                operationGroups: operationGroupsOf(module["operation_groups"]),
                operationRequires: module["operation_requires"] as? [String: [String]],
                operationDeferral: module["operation_deferral"] as? [String: Bool],
                events: eventsOf(module["events"]),
                richUi: richUiOf(module["rich_ui"]),
                roleDeclarations: module["role_declarations"],
                nonceVerified: module["nonce_verified"] as? Bool,
                incarnation: module["incarnation"] as? String,
                spawn: authorityInteger(module["spawn"], field: "catalog.spawn"),
                firstParty: wireBoolean(module["first_party"]),
                origin: (module["origin"] as? String).map(CatalogOrigin.init(rawValue:)),
                requestedDeclarationsDigest: module["requested_declarations_digest"] as? String,
                approvedDeclarationsDigest: module["approved_declarations_digest"] as? String,
                approvedDeclarations: module["approved_declarations"] as? [String: Any],
                requestedDeclarations: module["requested_declarations"] as? [String: Any]
            )
        }
    }

    /// Read the initial catalog generation and later coalesced advances. Return
    /// false from the callback to cancel. Like other calls, this owns the reader
    /// until it returns; the callback must not issue requests on this client.
    public func catalogWatch(
        admissionClass: AdmissionClass = .normal,
        onGeneration: (UInt64) -> Bool
    ) throws {
        try validateRequestAdmission(admissionClass)
        let corr = try allocateCorr()
        let key = InFlightKey(channel: 0, epoch: 0, corr: corr)
        inFlight.insert(key)
        defer { inFlight.remove(key) }
        let body = try JSONSerialization.data(withJSONObject: ["op": "catalog.watch"])
        try writeControlRequest(corr: corr, body: body, admissionClass: admissionClass)
        var ended = false
        defer {
            if !ended {
                try? transport.writeAll(encodeFrame(ty: .cancel, flags: 0, channel: 0, epoch: 0,
                                                  corr: corr, body: Data()))
            }
        }
        while true {
            let frame = try nextIngressFrame()
            guard frame.header.channel == 0, frame.header.epoch == 0, frame.header.corr == corr else { continue }
            switch frame.header.ty {
            case .response, .push, .streamData:
                if !onGeneration(try CatalogWatchEvent(body: frame.body).generation) { return }
            case .streamEnd:
                ended = true
                return
            case .error:
                ended = true
                throw remoteError(prefix: "catalog.watch rejected", body: frame.body)
            default:
                continue
            }
        }
    }

    /// A lifecycle reason observed for this exact connection and route epoch.
    public func routeCloseReason(for route: RouteHandle) -> RouteCloseReason? {
        guard route.connectionToken === connectionToken,
              let end = routeEndReasons[route.channel], end.epoch == route.epoch else { return nil }
        return end.reason
    }

    /// Fetch a tool provider's definitions in broca's `session.send` shape.
    public func toolProviderTools(
        moduleId: String,
        admissionClass: AdmissionClass = .normal
    ) throws -> [[String: Any]] {
        let body = try JSONSerialization.data(withJSONObject: ["op": "catalog.list"])
        let reply = try controlRequest(body: body, admissionClass: admissionClass)
        guard let obj = try JSONSerialization.jsonObject(with: reply) as? [String: Any],
              let modules = obj["modules"] as? [[String: Any]],
              let entry = modules.first(where: { ($0["module_id"] as? String) == moduleId })
        else { return [] }
        let roles = entry["roles"] as? [[String: Any]] ?? []
        guard let provider = roles.first(where: { ($0["role"] as? String) == "tool_provider" }),
              let tools = provider["tools"] as? [[String: Any]]
        else { return [] }
        return tools.compactMap { tool in
            guard let name = tool["name"] as? String else { return nil }
            return [
                "name": name,
                "description": tool["description"] as? String ?? "",
                "input_schema": tool["schema"] as? [String: Any] ?? ["type": "object"],
                "module": moduleId,
            ]
        }
    }

    /// Open a management-surface route and publish its full handle before any
    /// subsequent ingress frame can be read.
    public func routeOpenManagementSurface(
        moduleId: String,
        projectRoot: String,
        harness: String,
        session: String,
        consumerCapabilities: [String]? = nil,
        admissionClass: AdmissionClass = .normal
    ) throws -> RouteHandle {
        try withDeadline(.routeOpen) {
            try openManagementSurface(moduleId: moduleId, projectRoot: projectRoot, harness: harness,
                                      session: session, consumerCapabilities: consumerCapabilities,
                                      admissionClass: admissionClass)
        }
    }

    private func openManagementSurface(
        moduleId: String, projectRoot: String, harness: String, session: String,
        consumerCapabilities: [String]?, admissionClass: AdmissionClass
    ) throws -> RouteHandle {
        try validateRequestAdmission(admissionClass)
        var payload: [String: Any] = [
            "op": "route.open",
            "busy_refusals": true,
            "target": ["kind": "management_surface", "module_id": moduleId],
            "identity": ["project_root": projectRoot, "harness": harness, "session": session],
        ]
        if let consumerCapabilities {
            payload["consumer_capabilities"] = consumerCapabilities
        }
        if serverCapabilities.contains(ROUTE_CLOSE_REASONS_CAPABILITY) {
            payload["accepts_close_reasons"] = ACCEPTED_ROUTE_CLOSE_REASONS
        }
        let body = try JSONSerialization.data(withJSONObject: payload)
        let corr = try allocateCorr()
        let key = InFlightKey(channel: 0, epoch: 0, corr: corr)
        inFlight.insert(key)
        defer { inFlight.remove(key) }
        try writeControlRequest(corr: corr, body: body, admissionClass: admissionClass)

        while true {
            let frame: Frame
            do {
                frame = try nextIngressFrame()
            } catch {
                // A local read timeout/failure can race a daemon-side commit. Retain
                // the corr so a later successful response becomes an immediate
                // GOODBYE instead of orphaning the route.
                abandonedRouteOpens.insert(corr)
                throw error
            }
            guard frame.header.channel == 0, frame.header.epoch == 0,
                  frame.header.corr == corr
            else { continue }
            switch frame.header.ty {
            case .response:
                // Installation occurs in this dispatch turn, before return and
                // before the socket reader asks for another frame.
                return try installRouteOpen(frame.body)
            case .error:
                throw remoteError(prefix: "route.open rejected", body: frame.body)
            default:
                continue
            }
        }
    }

    /// Invoke one management operation using the generation-fenced route handle.
    public func callManagement(
        route: RouteHandle,
        method: String,
        params: [String: Any] = [:],
        admissionClass: AdmissionClass = .normal
    ) throws -> [String: Any] {
        let reply = try withDeadline(.call) {
            let body = try JSONSerialization.data(withJSONObject: ["method": method, "params": params])
            return try routeRequest(route: route, body: body, admissionClass: admissionClass)
        }
        // A void handler ends the request with an empty terminal frame rather
        // than a JSON object. There is no result payload to decode in that case.
        if reply.isEmpty { return [:] }
        guard let obj = try JSONSerialization.jsonObject(with: reply) as? [String: Any] else {
            throw SubcError(message: "\(method) reply was not a JSON object")
        }
        return obj
    }

    /// Send a route-scoped CANCEL. The caller supplies the corr of the operation
    /// being cancelled; the handle supplies the immutable route generation.
    public func cancel(
        route: RouteHandle,
        corr: UInt64,
        admissionClass: AdmissionClass = .normal
    ) throws {
        try ensureCurrent(route)
        try validateAdmission(admissionClass, for: .cancel)
        let flags = buildFlags(
            binary: false,
            priority: .interactive,
            last: false,
            admissionClass: admissionClass
        )
        try transport.writeAll(try encodeFrame(
            ty: .cancel,
            flags: flags,
            channel: route.channel,
            epoch: route.epoch,
            corr: corr,
            body: Data()
        ))
    }

    /// Close one live route. A stale or foreign handle fails before any write.
    public func closeRoute(
        _ route: RouteHandle,
        admissionClass: AdmissionClass = .normal
    ) throws {
        try ensureCurrent(route)
        try validateAdmission(admissionClass, for: .goodbye)
        try writeGoodbye(route, admissionClass: admissionClass)
        liveEpochs.removeValue(forKey: route.channel)
        busyRoutes.remove(route.channel)
    }

    /// Drive one broca session turn end-to-end using dedicated command and
    /// subscribe handles. Returns at the end of the run that answers `prompt`;
    /// `onEvent` also gets the events of other runs after `fromCursor`. If the
    /// session's event stream ends before that run, this throws a `SubcError`:
    /// the text so far isn't the whole answer. The same `sendId` continues it.
    public func runSessionTurn(
        moduleId: String,
        projectRoot: String,
        harness: String,
        session: String,
        prompt: String,
        provider: String,
        model: String,
        tools: [[String: Any]] = [],
        fromCursor: SubscribeCursor? = nil,
        sendId: String = UUID().uuidString,
        admissionClass: AdmissionClass = .normal,
        onEvent: (SessionEvent) -> Void
    ) throws -> SubscribeCursor? {
        let commandRoute = try routeOpenManagementSurface(
            moduleId: moduleId,
            projectRoot: projectRoot,
            harness: harness,
            session: session,
            admissionClass: admissionClass
        )
        var subscribeRouteForCleanup: RouteHandle?
        var subscribeCorrForCleanup: UInt64?
        var subscribeKeyForCleanup: InFlightKey?
        var sendKeyForCleanup: InFlightKey?
        var subscriptionEnded = false
        defer {
            if let subscribeKeyForCleanup { inFlight.remove(subscribeKeyForCleanup) }
            if let sendKeyForCleanup { inFlight.remove(sendKeyForCleanup) }
            if !subscriptionEnded,
               let subscribeRouteForCleanup,
               let subscribeCorrForCleanup
            {
                try? cancel(
                    route: subscribeRouteForCleanup,
                    corr: subscribeCorrForCleanup,
                    admissionClass: admissionClass
                )
            }
            try? closeRoute(commandRoute, admissionClass: admissionClass)
            if let subscribeRouteForCleanup {
                try? closeRoute(subscribeRouteForCleanup, admissionClass: admissionClass)
            }
        }

        let subscribeRoute = try routeOpenManagementSurface(
            moduleId: moduleId,
            projectRoot: projectRoot,
            harness: harness,
            session: session,
            admissionClass: admissionClass
        )
        subscribeRouteForCleanup = subscribeRoute

        var subscribeCorr = try allocateCorr()
        subscribeCorrForCleanup = subscribeCorr
        let fromValue: Any
        if let cursor = fromCursor {
            fromValue = ["wal_seq": cursor.walSeq, "sub_index": cursor.subIndex]
        } else {
            fromValue = "start"
        }
        var subscribeBody = try JSONSerialization.data(withJSONObject: [
            "method": "session.subscribe",
            "params": ["from": fromValue],
        ])
        try beginRouteRequest(
            route: subscribeRoute,
            corr: subscribeCorr,
            body: subscribeBody,
            admissionClass: admissionClass,
            subscription: true
        )

        var sendCorr = try allocateCorr()
        let sendBody = try JSONSerialization.data(withJSONObject: [
            "method": "session.send",
            "params": [
                "prompt": prompt,
                "model": ["provider": provider, "model": model],
                "tools": tools,
                "send_id": sendId,
            ],
        ])
        try beginRouteRequest(
            route: commandRoute,
            corr: sendCorr,
            body: sendBody,
            admissionClass: admissionClass
        )

        var subscribeKey = InFlightKey(
            channel: subscribeRoute.channel,
            epoch: subscribeRoute.epoch,
            corr: subscribeCorr
        )
        var sendKey = InFlightKey(
            channel: commandRoute.channel,
            epoch: commandRoute.epoch,
            corr: sendCorr
        )
        inFlight.formUnion([subscribeKey, sendKey])
        subscribeKeyForCleanup = subscribeKey
        sendKeyForCleanup = sendKey
        var subscribeRetry = BusyRetry(deadline: busyNow() + 30)
        var sendRetry = BusyRetry(deadline: busyNow() + 30)

        // The session's history can hold ends of other runs, and the events of
        // this turn's run can arrive before the reply that names it.
        var turn: SessionSendReply?
        var startedRun: String?
        var runBySubmission: [String: String] = [:]
        var endedRuns: Set<String> = []
        // What the caller has already when the history is read a second time.
        var alreadyReported: SubscribeCursor?
        var readsWholeHistory = fromCursor == nil
        func turnEnded() -> Bool {
            switch turn {
            case .run(let id, _)?: endedRuns.contains(id)
            case .queued(let submission)?: runBySubmission[submission].map { endedRuns.contains($0) } ?? false
            case nil: false
            }
        }

        var lastCursor: SubscribeCursor? = fromCursor
        func readHistoryFromStart() throws {
            readsWholeHistory = true
            alreadyReported = lastCursor
            inFlight.remove(subscribeKey)
            if !subscriptionEnded {
                try cancel(route: subscribeRoute, corr: subscribeCorr, admissionClass: admissionClass)
            }
            subscriptionEnded = false
            subscribeBody = try JSONSerialization.data(withJSONObject: [
                "method": "session.subscribe",
                "params": ["from": "start"],
            ])
            subscribeCorr = try allocateCorr()
            subscribeCorrForCleanup = subscribeCorr
            subscribeKey = InFlightKey(channel: subscribeRoute.channel, epoch: subscribeRoute.epoch, corr: subscribeCorr)
            subscribeKeyForCleanup = subscribeKey
            inFlight.insert(subscribeKey)
            try beginRouteRequest(route: subscribeRoute, corr: subscribeCorr, body: subscribeBody, admissionClass: admissionClass, subscription: true)
        }
        let endedEarly = SubcError(message:
            "The session's event stream ended before the run finished, so the answer is incomplete. Send the prompt again with the same sendId to get the rest.")
        var ingress = RequestIngress()
        while true {
            let frame = try nextRequestFrame(
                &ingress, requests: [(subscribeRoute, subscribeKey), (commandRoute, sendKey)],
                closeMessage: "route closed by daemon mid-turn"
            )
            let key = InFlightKey(
                channel: frame.header.channel,
                epoch: frame.header.epoch,
                corr: frame.header.corr
            )
            guard inFlight.contains(key) else { continue }
            if key == sendKey {
                if frame.header.ty == .error {
                    if try retryBusy(frame, route: commandRoute, retry: &sendRetry) {
                        inFlight.remove(sendKey)
                        sendCorr = try allocateCorr()
                        sendKey = InFlightKey(channel: commandRoute.channel, epoch: commandRoute.epoch, corr: sendCorr)
                        sendKeyForCleanup = sendKey
                        inFlight.insert(sendKey)
                        try beginRouteRequest(route: commandRoute, corr: sendCorr, body: sendBody, admissionClass: admissionClass)
                        continue
                    }
                    throw remoteError(prefix: "session.send rejected", body: frame.body)
                }
                guard frame.header.ty == .response || frame.header.ty == .streamEnd else { continue }
                inFlight.remove(sendKey)
                let reply = try SessionSendReply(body: frame.body)
                turn = reply
                if turnEnded() { return lastCursor }
                if case .run(_, finished: true) = reply, !readsWholeHistory {
                    // A resent prompt's run can have ended before the cursor, and
                    // the stream doesn't say when it has caught up. Read the
                    // history from its start, where the end is certain to come.
                    try readHistoryFromStart()
                } else if subscriptionEnded {
                    throw endedEarly
                }
                continue
            }
            guard key == subscribeKey else { continue }
            switch frame.header.ty {
            case .streamData:
                if let event = try decodeStreamEvent(frame.body) {
                    let isRepeated = event.isControl && alreadyReported.map {
                        (event.walSeq, event.subIndex) <= ($0.walSeq, $0.subIndex)
                    } ?? false
                    if !isRepeated {
                        if event.isControl { lastCursor = (event.walSeq, event.subIndex) }
                        onEvent(event)
                    }
                    if event.type == "run_started", let run = event.runId {
                        startedRun = run
                        if let submission = event.submissionId { runBySubmission[submission] = run }
                    }
                    // Older histories have ends without a run id.
                    if event.type == "run_finished" {
                        if let run = event.runId ?? startedRun {
                            endedRuns.insert(run)
                            if turnEnded() { return lastCursor }
                        } else if !readsWholeHistory {
                            // This run started before the cursor. Its start in
                            // the history says which run it is.
                            try readHistoryFromStart()
                        }
                    }
                }
            case .streamEnd:
                subscriptionEnded = true
                inFlight.remove(subscribeKey)
                // Until the reply is there, the run can be one whose end has
                // come already, or the prompt can have been refused.
                if turn != nil { throw endedEarly }
            case .error:
                if try retryBusy(frame, route: subscribeRoute, retry: &subscribeRetry) {
                    inFlight.remove(subscribeKey)
                    subscribeCorr = try allocateCorr()
                    subscribeCorrForCleanup = subscribeCorr
                    subscribeKey = InFlightKey(channel: subscribeRoute.channel, epoch: subscribeRoute.epoch, corr: subscribeCorr)
                    subscribeKeyForCleanup = subscribeKey
                    inFlight.insert(subscribeKey)
                    try beginRouteRequest(route: subscribeRoute, corr: subscribeCorr, body: subscribeBody, admissionClass: admissionClass, subscription: true)
                    continue
                }
                throw remoteError(prefix: "subscribe stream error", body: frame.body)
            default:
                continue
            }
        }
    }

    /// Close the connection and invalidate every handle minted by it.
    public func close() {
        liveEpochs.removeAll()
        busyRoutes.removeAll()
        routeEndReasons.removeAll()
        transport.close()
    }

    private func controlRequest(body: Data, admissionClass: AdmissionClass) throws -> Data {
        try withDeadline(.call) {
            try performControlRequest(body: body, admissionClass: admissionClass)
        }
    }

    private func performControlRequest(body: Data, admissionClass: AdmissionClass) throws -> Data {
        try validateRequestAdmission(admissionClass)
        let corr = try allocateCorr()
        let key = InFlightKey(channel: 0, epoch: 0, corr: corr)
        inFlight.insert(key)
        defer { inFlight.remove(key) }
        try writeControlRequest(corr: corr, body: body, admissionClass: admissionClass)
        while true {
            let frame = try nextIngressFrame()
            guard frame.header.channel == 0, frame.header.epoch == 0,
                  frame.header.corr == corr
            else { continue }
            switch frame.header.ty {
            case .response, .streamEnd:
                return frame.body
            case .error:
                throw remoteError(prefix: "control request rejected", body: frame.body)
            default:
                continue
            }
        }
    }

    private func routeRequest(
        route: RouteHandle,
        body: Data,
        admissionClass: AdmissionClass
    ) throws -> Data {
        try ensureCurrent(route)
        try validateRequestAdmission(admissionClass)
        var corr = try allocateCorr()
        var key = InFlightKey(channel: route.channel, epoch: route.epoch, corr: corr)
        inFlight.insert(key)
        defer { inFlight.remove(key) }
        try beginRouteRequest(
            route: route,
            corr: corr,
            body: body,
            admissionClass: admissionClass
        )
        var retry = BusyRetry(deadline: busyNow() + 30)
        var ingress = RequestIngress()
        while true {
            let frame = try nextRequestFrame(
                &ingress, requests: [(route, key)], closeMessage: "route closed while request was in flight"
            )
            let frameKey = InFlightKey(
                channel: frame.header.channel,
                epoch: frame.header.epoch,
                corr: frame.header.corr
            )
            guard frameKey == key else { continue }
            switch frame.header.ty {
            case .response, .streamEnd:
                return frame.body
            case .error:
                if try retryBusy(frame, route: route, retry: &retry) {
                    inFlight.remove(key)
                    corr = try allocateCorr()
                    key = InFlightKey(channel: route.channel, epoch: route.epoch, corr: corr)
                    inFlight.insert(key)
                    try beginRouteRequest(route: route, corr: corr, body: body, admissionClass: admissionClass)
                    continue
                }
                throw remoteError(
                    prefix: "request on route \(route.channel):\(route.epoch) rejected",
                    body: frame.body
                )
            default:
                continue
            }
        }
    }

    private func beginRouteRequest(
        route: RouteHandle,
        corr: UInt64,
        body: Data,
        admissionClass: AdmissionClass,
        subscription: Bool = false
    ) throws {
        try ensureCurrent(route)
        try validateRequestAdmission(admissionClass)
        let flags = buildFlags(
            binary: false,
            priority: .interactive,
            last: false,
            admissionClass: admissionClass
        )
        try transport.writeAll(try encodeFrame(
            ty: .request,
            flags: flags | (subscription && busyRoutes.contains(route.channel) ? SUBSCRIPTION_FLAG : 0),
            channel: route.channel,
            epoch: route.epoch,
            corr: corr,
            body: body
        ))
    }

    private func writeControlRequest(
        corr: UInt64,
        body: Data,
        admissionClass: AdmissionClass
    ) throws {
        let flags = buildFlags(
            binary: false,
            priority: .interactive,
            last: false,
            admissionClass: admissionClass
        )
        try transport.writeAll(try encodeFrame(
            ty: .request,
            flags: flags,
            channel: 0,
            epoch: 0,
            corr: corr,
            body: body
        ))
    }

    private func nextRequestFrame(
        _ ingress: inout RequestIngress,
        requests: [(RouteHandle, InFlightKey)],
        closeMessage: String
    ) throws -> Frame {
        while true {
            let frame: Frame
            if let first = ingress.goodbyes.values.min(by: { $0.deadline < $1.deadline }),
               let socket = transport as? RouteGoodbyeTransport {
                socket.routeGoodbyeDeadline = first.deadline
                defer { socket.routeGoodbyeDeadline = nil }
                do {
                    frame = try nextIngressFrame(goodbyes: ingress.goodbyes, deadline: first.deadline)
                } catch is RouteGoodbyeDeadlineElapsed {
                    throw first.error
                }
            } else {
                frame = try nextIngressFrame()
            }

            let key = InFlightKey(channel: frame.header.channel, epoch: frame.header.epoch, corr: frame.header.corr)
            if frame.header.ty == .goodbye,
               let (route, request) = requests.first(where: { ($0.0.channel, $0.0.epoch) == (key.channel, key.epoch) }) {
                let error = SubcError(message: closeMessage, code: nil, closeReason: routeCloseReason(for: route))
                // Drain GOODBYEs and relayed module GOODBYEs are both unmarked.
                // The handle is already closed; only an unanswered request can wait.
                guard transport is RouteGoodbyeTransport, inFlight.contains(request), !ingress.answered.contains(request)
                else { throw error }
                ingress.goodbyes[request] = RequestIngress.Goodbye(deadline: busyNow() + 0.250, error: error)
                continue
            }
            switch frame.header.ty {
            case .push, .streamData:
                if inFlight.contains(key) { ingress.answered.insert(key) }
            case .response, .streamEnd, .error:
                ingress.goodbyes.removeValue(forKey: key)
                ingress.answered.remove(key)
            default:
                break
            }
            return frame
        }
    }

    private func nextIngressFrame(
        goodbyes: [InFlightKey: RequestIngress.Goodbye] = [:], deadline: TimeInterval? = nil
    ) throws -> Frame {
        while true {
            if let deadline {
                try Task.checkCancellation()
                try (transport as? POSIXTransport)?.checkOperationDeadline()
                guard busyNow() < deadline else { throw RouteGoodbyeDeadlineElapsed() }
            }
            let frame = try readFrame(from: transport)
            if frame.header.channel == 0 {
                if try consumeLateRouteOpen(frame) { continue }
                if frame.header.ty == .push, let push = RouteControlPush(body: frame.body) {
                    for channel in push.channels {
                        if let epoch = liveEpochs[channel] {
                            routeEndReasons[channel] = (epoch, push.reason)
                        }
                    }
                }
                return frame
            }
            guard liveEpochs[frame.header.channel] == frame.header.epoch else {
                let key = InFlightKey(channel: frame.header.channel, epoch: frame.header.epoch, corr: frame.header.corr)
                if let goodbye = goodbyes[key], busyNow() < goodbye.deadline, isTerminalAfterGoodbye(frame) {
                    return frame
                }
                droppedIngressFrames &+= 1
                continue
            }
            if frame.header.ty == .goodbye {
                liveEpochs.removeValue(forKey: frame.header.channel)
                busyRoutes.remove(frame.header.channel)
            }
            return frame
        }
    }

    private func isTerminalAfterGoodbye(_ frame: Frame) -> Bool {
        switch frame.header.ty {
        case .response, .streamEnd:
            return true
        case .error:
            let body = (try? JSONSerialization.jsonObject(with: frame.body)) as? [String: Any]
            switch body?["code"] as? String {
            case "unknown_channel", "stale_route_epoch", "module_reloading":
                return frame.header.daemonOrigin
            case "route_busy":
                return false
            default:
                return true
            }
        default:
            return false
        }
    }

    private func consumeLateRouteOpen(_ frame: Frame) throws -> Bool {
        guard abandonedRouteOpens.contains(frame.header.corr),
              frame.header.channel == 0, frame.header.epoch == 0
        else { return false }
        guard frame.header.ty == .response || frame.header.ty == .error else { return false }
        abandonedRouteOpens.remove(frame.header.corr)
        guard frame.header.ty == .response else { return true }

        let route = try installRouteOpen(frame.body)
        do {
            try writeGoodbye(route, admissionClass: .normal)
            liveEpochs.removeValue(forKey: route.channel)
        } catch {
            // A committed late route must not remain orphaned if its GOODBYE
            // cannot be queued; owner cleanup on connection close is the floor.
            close()
            throw error
        }
        return true
    }

    private func installRouteOpen(_ body: Data) throws -> RouteHandle {
        guard let object = try JSONSerialization.jsonObject(with: body) as? [String: Any] else {
            throw SubcError(message: "route.open returned no valid route_channel/route_epoch")
        }
        let channel = try exactWireUInt(
            object["route_channel"],
            field: "route_channel",
            max: UInt64(UInt16.max)
        )
        let epoch = try exactWireUInt(
            object["route_epoch"],
            field: "route_epoch",
            max: UInt64(UInt32.max)
        )
        let route = RouteHandle(
            channel: UInt16(channel),
            epoch: UInt32(epoch),
            connectionToken: connectionToken,
            target: try RouteOpenTarget.read(object["target"])
        )
        liveEpochs[route.channel] = route.epoch
        routeEndReasons.removeValue(forKey: route.channel)
        busyRoutes.remove(route.channel)
        if object["request_window"] != nil { busyRoutes.insert(route.channel) }
        return route
    }

    private func retryBusy(_ frame: Frame, route: RouteHandle, retry: inout BusyRetry) throws -> Bool {
        let body = (try? JSONSerialization.jsonObject(with: frame.body)) as? [String: Any]
        guard isRouteBusyRetryable(
            flags: frame.header.flags, code: body?["code"] as? String,
            routeOptedIn: busyRoutes.contains(route.channel)
        ) else { return false }

        let refusal = RouteBusyError(body: frame.body)
        guard busyNow() < retry.deadline else { throw refusal }
        let end = min(retry.deadline, busyNow() + retry.delay * (0.5 + busyRandom() * 0.5))
        retry.delay = min(1, retry.delay * 2)
        // Short sleeps keep synchronous backoff responsive to Task cancellation.
        let socket = transport as? POSIXTransport
        while busyNow() < end {
            try Task<Never, Never>.checkCancellation()
            var delay = min(0.01, end - busyNow())
            if let deadline = socket?.operationDeadline {
                let remaining = deadline - ProcessInfo.processInfo.systemUptime
                guard remaining > 0 else { throw SocketDeadlineElapsed() }
                delay = min(delay, remaining)
            }
            try busySleep(delay)
        }
        try socket?.checkOperationDeadline()
        try Task<Never, Never>.checkCancellation()
        guard busyNow() < retry.deadline else { throw refusal }
        try ensureCurrent(route)
        return true
    }

    private func exactWireUInt(_ value: Any?, field: String, max: UInt64) throws -> UInt64 {
        guard let number = value as? NSNumber else {
            throw SubcError(message: "route.open field '\(field)' is missing or not a number")
        }
        // JSONSerialization represents booleans as CFBoolean-backed NSNumbers, so reject
        // them before integer conversion can silently turn true and false into 1 and 0.
        if CFGetTypeID(number) == CFBooleanGetTypeID() {
            throw SubcError(message: "route.open field '\(field)' must be an integer, not a boolean")
        }
        let double = number.doubleValue
        guard double.isFinite, double == double.rounded(.towardZero) else {
            throw SubcError(message: "route.open field '\(field)' must be an integer")
        }
        let integer = number.uint64Value
        guard double >= 1, integer >= 1, integer <= max else {
            throw SubcError(message: "route.open field '\(field)' out of range")
        }
        return integer
    }

    private func ensureCurrent(_ route: RouteHandle) throws {
        guard route.connectionToken === connectionToken else {
            throw ClientLocalError.staleConnectionToken
        }
        guard liveEpochs[route.channel] == route.epoch else {
            throw ClientLocalError.routeNotLive(channel: route.channel, epoch: route.epoch)
        }
    }

    private func validateRequestAdmission(_ admissionClass: AdmissionClass) throws {
        try validateAdmission(admissionClass, for: .request)
    }

    private func validateAdmission(_ admissionClass: AdmissionClass, for frameType: FrameType) throws {
        if admissionClass == .sheddable,
           frameType != .push, frameType != .streamData
        {
            throw ClientLocalError.illegalAdmissionClass(admissionClass, frameType)
        }
    }

    private func writeGoodbye(
        _ route: RouteHandle,
        admissionClass: AdmissionClass
    ) throws {
        let flags = buildFlags(
            binary: false,
            priority: .passive,
            last: false,
            admissionClass: admissionClass
        )
        try transport.writeAll(try encodeFrame(
            ty: .goodbye,
            flags: flags,
            channel: route.channel,
            epoch: route.epoch,
            corr: 0,
            body: Data()
        ))
    }

    private func allocateCorr() throws -> UInt64 {
        guard !corrExhausted else {
            close()
            throw ClientLocalError.correlationExhausted
        }
        let corr = nextCorr
        if corr == UInt64.max {
            corrExhausted = true
        } else {
            nextCorr += 1
        }
        return corr
    }

    private func remoteError(prefix: String, body: Data) -> SubcError {
        let message = String(data: body, encoding: .utf8) ?? "<binary>"
        let object = (try? JSONSerialization.jsonObject(with: body)) as? [String: Any]
        var error = SubcError(message: "\(prefix): \(message)", code: object?["code"] as? String)
        if let detail = object?["detail"] {
            error.detail = try? JSONSerialization.data(withJSONObject: detail, options: [.fragmentsAllowed])
            error.expectedBack = wireBoolean((detail as? [String: Any])?["expected_back"])
        }
        return error
    }
}

/// Which run answers a prompt, as `session.send` replies: the run itself, or
/// the queued prompt that a later `run_started` names.
private enum SessionSendReply {
    case run(String, finished: Bool)
    case queued(submission: String)

    init(body: Data) throws {
        let object = (try? JSONSerialization.jsonObject(with: body)) as? [String: Any]
        let reply = object?["result"] as? [String: Any]
        if let run = reply?["run_id"] as? String {
            self = .run(run, finished: reply?["state"] as? String == "finished")
        } else if let submission = reply?["submission_id"] as? String {
            self = .queued(submission: submission)
        } else {
            throw SubcError(message: "session.send reply named neither a run nor a queued prompt")
        }
    }
}

// Decode a subscribe StreamData body into a renderable SessionEvent. Two shapes:
//   control: { kind:"control", cursor:{wal_seq, sub_index}, unit:{type,...} }  (durable)
//   display: { kind:"display", event:{type:"text_delta", delta, ...} }         (live, lossy)
func decodeStreamEvent(_ body: Data) throws -> SessionEvent? {
    guard let v = try JSONSerialization.jsonObject(with: body) as? [String: Any] else {
        throw SubcError(message: "subscribe event not a JSON object")
    }
    if (v["kind"] as? String) == "display" {
        return decodeDisplayEvent(v)
    }
    guard (v["kind"] as? String) == "control" else { return nil }
    let cursor = v["cursor"] as? [String: Any]
    let walSeq: UInt64
    if let rawWalSeq = cursor?["wal_seq"] {
        guard let value = rawWalSeq as? Int, let decoded = UInt64(exactly: value) else {
            throw SubcError(message: "control event cursor.wal_seq must be a nonnegative UInt64")
        }
        walSeq = decoded
    } else {
        walSeq = 0
    }
    let subIndex: UInt32
    if let rawSubIndex = cursor?["sub_index"] {
        guard let value = rawSubIndex as? Int, let decoded = UInt32(exactly: value) else {
            throw SubcError(message: "control event cursor.sub_index must be a nonnegative UInt32")
        }
        subIndex = decoded
    } else {
        subIndex = 0
    }
    guard let unit = v["unit"] as? [String: Any], let type = unit["type"] as? String else {
        throw SubcError(message: "control event missing unit.type")
    }
    let runId: String? = ["run_started", "run_finished"].contains(type) ? (unit["run_id"] as? String) : nil
    let submissionId: String? = type == "run_started" ? (unit["submission_id"] as? String) : nil

    // A terminal typed error: { type: "error", error: { class, message, status?, ... } }.
    // The wire carries this on the control lane; surfacing it is the client's job (an
    // unrendered error is the difference between a blank bubble and a real diagnosis).
    var text = extractText(type: type, unit: unit)
    var errorClass: String? = nil
    var errorStatus: Int? = nil
    if type == "error", let err = unit["error"] as? [String: Any] {
        text = err["message"] as? String
        errorClass = err["class"] as? String
        errorStatus = err["status"] as? Int
    }
    // run_finished carries the terminal reason (snake_case); a non-`completed` reason means
    // the run failed/stopped without producing a normal answer.
    let finishReason = type == "run_finished" ? (unit["reason"] as? String) : nil
    return SessionEvent(
        walSeq: walSeq, subIndex: subIndex, type: type, text: text,
        runId: runId, submissionId: submissionId, errorClass: errorClass, errorStatus: errorStatus,
        finishReason: finishReason, isControl: true)
}

// Decode a live display event { kind:"display", event:{ type, delta, ... } }. Only
// text_delta carries renderable assistant text; reasoning/tool-input deltas and the
// gap/reset markers are surfaced by type with no text so the view can ignore them.
private func decodeDisplayEvent(_ v: [String: Any]) -> SessionEvent? {
    guard let event = v["event"] as? [String: Any], let type = event["type"] as? String else {
        return nil
    }
    let text = type == "text_delta" ? (event["delta"] as? String) : nil
    return SessionEvent(
        walSeq: 0, subIndex: 0, type: type, text: text,
        runId: nil, submissionId: nil, errorClass: nil, errorStatus: nil, finishReason: nil, isControl: false)
}

private func extractText(type: String, unit: [String: Any]) -> String? {
    switch type {
    case "assistant_message":
        let content = (unit["message"] as? [String: Any])?["content"] as? [[String: Any]] ?? []
        let text = content.compactMap { block -> String? in
            (block["type"] as? String) == "text" ? block["text"] as? String : nil
        }.joined()
        return text.isEmpty ? nil : text
    case "tool_call":
        // Render as `name(compact-args)` so the transcript shows what ran. The
        // input can be large (e.g. a write); cap it for the caption.
        if let call = unit["call"] as? [String: Any], let name = call["tool_name"] as? String {
            var args = ""
            if let input = call["input"],
               let data = try? JSONSerialization.data(withJSONObject: input),
               let s = String(data: data, encoding: .utf8) {
                args = s.count > 200 ? String(s.prefix(200)) + "…" : s
            }
            return "\(name)(\(args))"
        }
        return nil
    case "tool_result":
        return (unit["result"] as? [String: Any])?["output"].flatMap { ($0 as? [String: Any])?["text"] as? String }
    default:
        return nil
    }
}

private func operationGroupsOf(_ value: Any?) -> [String: CatalogOperationGroup]? {
    guard let groups = value as? [String: [String: Any]] else { return nil }
    var decoded: [String: CatalogOperationGroup] = [:]
    for (id, group) in groups {
        guard let title = group["title"] as? String,
              let operations = group["operations"] as? [String] else { return nil }
        decoded[id] = CatalogOperationGroup(title: title, description: group["description"] as? String, operations: operations)
    }
    return decoded
}

private func richUiOf(_ value: Any?) -> CatalogRichUiDescriptor? {
    guard let descriptor = value as? [String: Any],
          let schema = descriptor["schema"] as? String,
          let manifestDigest = descriptor["manifest_digest"] as? String,
          let bytes = descriptor["bytes"] as? UInt64,
          let chunks = descriptor["chunks"] as? UInt32
    else { return nil }
    return CatalogRichUiDescriptor(
        schema: schema,
        manifestDigest: manifestDigest,
        bytes: bytes,
        chunks: chunks
    )
}

private func eventsOf(_ value: Any?) -> [CatalogEventDeclaration]? {
    guard let objects = value as? [[String: Any]] else { return nil }
    return objects.compactMap { event in
        guard let name = event["name"] as? String,
              let version = event["version"] as? UInt32,
              let headers = event["headers"] as? [String]
        else { return nil }
        return CatalogEventDeclaration(
            name: name,
            version: version,
            headers: headers,
            summary: event["summary"] as? String,
            bodySchema: event["body_schema"] as? [String: Any]
        )
    }
}

private func rolesOf(_ value: Any?) -> [String] {
    // Each ProviderRole serializes as an internally-tagged object
    // { "role": "management_surface", ... } (serde tag = "role").
    if let objs = value as? [[String: Any]] {
        return objs.compactMap { $0["role"] as? String }
    }
    return []
}
