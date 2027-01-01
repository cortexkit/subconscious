import Foundation
import Darwin
import XCTest
@testable import SubcClient

private enum ReaderTransportError: Error { case noReply }

private final class ReaderTransport: Transport, CapabilityProbeTransport, RouteGoodbyeTransport {
    var capabilityProbeDeadline: TimeInterval?
    var routeGoodbyeDeadline: TimeInterval?
    var now: TimeInterval = 10
    var eof = false
    var bytes = Data()
    var writes: [Frame] = []
    var closed = false
    var onWrite: ((Frame, ReaderTransport) throws -> Void)?

    func writeAll(_ data: Data) throws {
        let header = try decodeHeader(Data(data.prefix(HEADER_LEN)))
        let frame = Frame(header: header, body: Data(data.dropFirst(HEADER_LEN)))
        writes.append(frame)
        try onWrite?(frame, self)
    }

    func enqueue(_ frame: Frame, type: FrameType = .response, json: [String: Any], channel: UInt16 = 0,
                 epoch: UInt32 = 0, corr: UInt64? = nil, flags: UInt8 = 0) throws {
        bytes.append(try encodeFrame(ty: type, flags: flags, channel: channel, epoch: epoch,
                                     corr: corr ?? frame.header.corr,
                                     body: JSONSerialization.data(withJSONObject: json)))
    }

    func goodbye(_ request: Frame) throws {
        bytes.append(try encodeFrame(ty: .goodbye, flags: 0, channel: request.header.channel,
                                     epoch: request.header.epoch, corr: 0, body: Data()))
    }

    func readExact(_ n: Int) throws -> Data {
        guard bytes.count >= n else {
            if !eof, let routeGoodbyeDeadline {
                now = routeGoodbyeDeadline
                throw RouteGoodbyeDeadlineElapsed()
            }
            throw ReaderTransportError.noReply
        }
        let result = Data(bytes.prefix(n))
        bytes.removeFirst(n)
        return result
    }

    func close() { closed = true }
}

final class ReaderSkewTests: XCTestCase {
    private let target: [String: Any] = [
        "incarnation": "daemon", "kind": "spawn", "spawn": 17, "authority_epoch": 3,
        "first_party": true, "approved_declarations_digest": "approved",
    ]

    private func open(_ client: SubcClient) throws -> RouteHandle {
        try client.routeOpenManagementSurface(moduleId: "module", projectRoot: "/work",
                                              harness: "test", session: "session")
    }

    private func routeTransport(target: Any? = nil) -> ReaderTransport {
        let transport = ReaderTransport()
        transport.onWrite = { frame, transport in
            var body: [String: Any] = ["route_channel": 7, "route_epoch": 2]
            body["target"] = target
            try transport.enqueue(frame, json: body)
        }
        return transport
    }

    func testGoodbyeKeepsDaemonRefusalForUnansweredCall() throws {
        for code in ["unknown_channel", "stale_route_epoch", "module_reloading"] {
            let transport = routeTransport()
            let client = SubcClient(transport: transport, busyNow: { transport.now })
            let route = try open(client)
            transport.onWrite = { frame, transport in
                try transport.goodbye(frame)
                try transport.enqueue(frame, type: .error, json: ["code": code, "message": "never forwarded"],
                                      channel: route.channel, epoch: route.epoch, flags: DAEMON_ORIGIN_FLAG)
            }
            XCTAssertThrowsError(try client.callManagement(route: route, method: "write")) {
                XCTAssertEqual(($0 as? SubcError)?.code, code)
            }
            XCTAssertEqual(transport.now, 10)
            XCTAssertThrowsError(try client.callManagement(route: route, method: "write")) {
                XCTAssertEqual($0 as? ClientLocalError, .routeNotLive(channel: route.channel, epoch: route.epoch))
            }
            XCTAssertEqual(transport.writes.count, 2)
        }
    }

    func testGoodbyeExpiresWithOriginalErrorAndIgnoresUnmarkedRefusal() throws {
        let transport = routeTransport()
        let client = SubcClient(transport: transport, busyNow: { transport.now })
        let route = try open(client)
        transport.onWrite = { frame, transport in
            try transport.goodbye(frame)
            try transport.enqueue(frame, type: .error, json: ["code": "unknown_channel", "message": "unmarked"],
                                  channel: route.channel, epoch: route.epoch)
        }
        XCTAssertThrowsError(try client.callManagement(route: route, method: "write")) {
            XCTAssertEqual(($0 as? SubcError)?.message, "route closed while request was in flight")
            XCTAssertNil(($0 as? SubcError)?.code)
        }
        XCTAssertEqual(transport.now, 10.250)
    }

    func testGoodbyeFiltersAnotherEpochAndCorrelationBeforeChannelReuse() throws {
        let transport = routeTransport()
        let client = SubcClient(transport: transport, busyNow: { transport.now })
        let route = try open(client)
        transport.onWrite = { frame, transport in
            try transport.goodbye(frame)
            try transport.enqueue(frame, json: ["wrong": "epoch"], channel: route.channel, epoch: route.epoch + 1)
            try transport.enqueue(frame, json: ["wrong": "corr"], channel: route.channel,
                                  epoch: route.epoch, corr: frame.header.corr + 1)
            try transport.enqueue(frame, json: ["answer": "old"], channel: route.channel, epoch: route.epoch)
        }
        XCTAssertEqual(try client.callManagement(route: route, method: "write")["answer"] as? String, "old")
        transport.onWrite = { frame, transport in
            try transport.enqueue(frame, json: ["route_channel": route.channel, "route_epoch": route.epoch + 1])
        }
        let replacement = try open(client)
        transport.onWrite = { frame, transport in
            try transport.enqueue(frame, json: ["wrong": "old route"], channel: route.channel, epoch: route.epoch)
            try transport.enqueue(frame, json: ["answer": "new"], channel: replacement.channel, epoch: replacement.epoch)
        }
        XCTAssertEqual(try client.callManagement(route: replacement, method: "write")["answer"] as? String, "new")
        XCTAssertEqual(client.droppedIngressFrames, 3)
    }

    func testGoodbyeAfterProgressDoesNotWait() throws {
        let transport = routeTransport()
        let client = SubcClient(transport: transport, busyNow: { transport.now })
        let route = try open(client)
        transport.onWrite = { frame, transport in
            try transport.enqueue(frame, type: .streamData, json: ["progress": 1],
                                  channel: route.channel, epoch: route.epoch)
            try transport.goodbye(frame)
        }
        XCTAssertThrowsError(try client.callManagement(route: route, method: "write")) {
            XCTAssertEqual(($0 as? SubcError)?.message, "route closed while request was in flight")
        }
        XCTAssertEqual(transport.now, 10)
    }

    func testGoodbyeWaitEndsOnConnectionDrop() throws {
        let transport = routeTransport()
        let client = SubcClient(transport: transport, busyNow: { transport.now })
        let route = try open(client)
        transport.onWrite = { frame, transport in
            try transport.goodbye(frame)
            transport.eof = true
        }
        XCTAssertThrowsError(try client.callManagement(route: route, method: "write")) {
            XCTAssertEqual($0 as? ReaderTransportError, .noReply)
        }
        XCTAssertEqual(transport.now, 10)
        XCTAssertNil(transport.routeGoodbyeDeadline)
    }

    func testGoodbyeKeepsDaemonRefusalForUnansweredSessionSend() throws {
        let transport = ReaderTransport()
        let client = SubcClient(transport: transport, busyNow: { transport.now })
        var channel: UInt16 = 6
        transport.onWrite = { frame, transport in
            guard frame.header.ty == .request else { return }
            if frame.header.channel == 0 {
                channel += 1
                try transport.enqueue(frame, json: ["route_channel": channel, "route_epoch": 1])
            } else if frame.header.channel == 7 {
                try transport.goodbye(frame)
                try transport.enqueue(frame, type: .error, json: ["code": "unknown_channel", "message": "never forwarded"],
                                      channel: frame.header.channel, epoch: frame.header.epoch, flags: DAEMON_ORIGIN_FLAG)
            }
        }
        XCTAssertThrowsError(try client.runSessionTurn(moduleId: "module", projectRoot: "/work", harness: "test",
                                                       session: "session", prompt: "hello", provider: "example", model: "example",
                                                       onEvent: { _ in })) {
            XCTAssertEqual(($0 as? SubcError)?.code, "unknown_channel")
            XCTAssertTrue(($0 as? SubcError)?.message.contains("session.send rejected") == true)
        }
        XCTAssertEqual(transport.now, 10)
    }

    private func catalog(_ modules: [[String: Any]]) throws -> [CatalogEntry] {
        let transport = ReaderTransport()
        transport.onWrite = { frame, transport in try transport.enqueue(frame, json: ["modules": modules]) }
        let entries = try SubcClient(transport: transport).catalogList(moduleId: "module")
        let request = try XCTUnwrap(try JSONSerialization.jsonObject(with: transport.writes[0].body) as? [String: Any])
        XCTAssertEqual(request["module_id"] as? String, "module")
        return entries
    }

    func testCatalogSnapshotReadsCompletenessAndRefusesAnUnreadableList() throws {
        func snapshot(_ body: [String: Any], moduleId: String? = nil) throws -> CatalogSnapshot {
            let transport = ReaderTransport()
            transport.onWrite = { frame, transport in try transport.enqueue(frame, json: body) }
            let snapshot = try SubcClient(transport: transport).catalogSnapshot(moduleId: moduleId)
            let request = try XCTUnwrap(
                try JSONSerialization.jsonObject(with: transport.writes[0].body) as? [String: Any])
            XCTAssertEqual(request["op"] as? String, "catalog.list")
            XCTAssertEqual(request["module_id"] as? String, moduleId)
            return snapshot
        }
        let samples = URL(fileURLWithPath: #filePath)
            .appendingPathComponent("../../../../../vectors/catalog-complete-v1").standardizedFileURL
        for (name, moduleId, modules, complete) in [
            ("starting", nil, ["sample-notes"], false),
            ("complete", nil, ["ckbus", "sample-notes"], true),
            ("replacing", nil, ["ckbus", "sample-notes"], false),
            ("no-message-bus", nil, ["sample-notes"], true),
            ("message-bus.starting", "ckbus", [], false),
            ("message-bus.absent", "ckbus", [], true),
        ] as [(String, String?, [String], Bool)] {
            let data = try Data(contentsOf: samples.appendingPathComponent("catalog-list.\(name).reply.json"))
            let body = try XCTUnwrap(try JSONSerialization.jsonObject(with: data) as? [String: Any])
            let read = try snapshot(body, moduleId: moduleId)
            XCTAssertEqual(read.modules.map(\.moduleId), modules, name)
            XCTAssertEqual(read.catalogComplete, complete, name)
            XCTAssertEqual(read.generation, (body["generation"] as? NSNumber)?.uint64Value, name)
        }

        XCTAssertNil(try snapshot(["generation": 3, "modules": []]).catalogComplete)
        XCTAssertNil(try snapshot(["generation": 3, "modules": [], "catalog_complete": "true"]).catalogComplete)
        XCTAssertNil(try snapshot(["generation": 3, "modules": [], "catalog_complete": 1]).catalogComplete)
        XCTAssertThrowsError(try snapshot(["generation": 3, "catalog_complete": true]))
        XCTAssertThrowsError(try snapshot(["modules": [], "catalog_complete": true]))
    }

    func testReaderSkewCatalogFieldsAndLegacyAbsence() throws {
        let entries = try catalog([
            ["module_id": "module", "incarnation": "daemon", "spawn": MAX_ATTESTATION_INTEGER,
             "first_party": true, "origin": "release", "requested_declarations_digest": "requested",
             "approved_declarations_digest": "approved", "approved_declarations": ["provider": ["key": true]],
             "requested_declarations": ["provider": ["future": [1, 2, 3]]]],
            ["module_id": "legacy"],
        ])
        XCTAssertEqual(entries[0].incarnation, "daemon")
        XCTAssertEqual(entries[0].spawn, MAX_ATTESTATION_INTEGER)
        XCTAssertEqual(entries[0].firstParty, true)
        XCTAssertEqual(entries[0].origin, .release)
        XCTAssertEqual(entries[0].requestedDeclarationsDigest, "requested")
        XCTAssertEqual(entries[0].approvedDeclarationsDigest, "approved")
        XCTAssertEqual((entries[0].approvedDeclarations?["provider"] as? [String: Bool])?["key"], true)
        XCTAssertEqual((entries[0].requestedDeclarations?["provider"] as? [String: [Int]])?["future"], [1, 2, 3])
        XCTAssertNil(entries[1].incarnation)
        XCTAssertNil(entries[1].spawn)
        XCTAssertNil(entries[1].firstParty)
        XCTAssertNil(entries[1].origin)
        XCTAssertNil(entries[1].requestedDeclarationsDigest)
        XCTAssertNil(entries[1].approvedDeclarationsDigest)
        XCTAssertNil(entries[1].approvedDeclarations)
        XCTAssertNil(entries[1].requestedDeclarations)
    }

    func testReaderSkewCatalogRejectsUnsafeSpawn() throws {
        for value: Any in [MAX_ATTESTATION_INTEGER + 1, UInt64.max, -1, true, 1.25] {
            XCTAssertThrowsError(try catalog([["module_id": "module", "spawn": value]]), "accepted \(value)")
        }
    }

    func testReaderSkewCatalogLifecycleState() throws {
        let entries = try catalog([
            ["module_id": "warming", "state": "running", "ready": false],
            ["module_id": "stopped", "state": "stopped", "ready": false, "control_ops": ["inspect"]],
            ["module_id": "future", "state": "paused", "ready": true],
            ["module_id": "legacy-ready", "ready": true],
            ["module_id": "legacy-warming", "ready": false],
            ["module_id": "legacy"],
        ])
        XCTAssertEqual(entries.map(\.state), ["running", "stopped", "paused", nil, nil, nil])
        XCTAssertEqual(entries.map(\.ready), [false, false, true, true, false, true])
        XCTAssertEqual(entries.map(\.isRunning), [true, false, false, true, true, true])
        let stopped = try XCTUnwrap(entries.first { $0.moduleId == "stopped" })
        XCTAssertEqual(stopped.controlOps, ["inspect"])
        XCTAssertNil(stopped.incarnation)
        XCTAssertNil(stopped.spawn)
        XCTAssertNil(stopped.nonceVerified)
        XCTAssertNil(stopped.firstParty)
        XCTAssertNil(stopped.origin)
    }

    func testReaderSkewCatalogConfiguredEnabled() throws {
        let entries = try catalog([
            ["module_id": "runtime-stopped", "state": "disabled", "configured_enabled": true],
            ["module_id": "settings-disabled", "state": "disabled", "configured_enabled": false],
            ["module_id": "legacy"],
        ])
        XCTAssertEqual(entries.map(\.configuredEnabled), [true, false, nil])
    }

    func testReaderSkewUnknownOriginReadsAsOther() throws {
        let entries = try catalog(["future", "other", "development", "release"].map {
            ["module_id": "module", "origin": $0]
        })
        XCTAssertEqual(entries.map(\.origin), [.other, .other, .development, .release])
    }

    func testReaderSkewRouteTargetIsRetainedAndLegacyAbsent() throws {
        let route = try open(SubcClient(transport: routeTransport(target: target)))
        let decoded = try XCTUnwrap(route.target)
        XCTAssertEqual(decoded.incarnation, "daemon")
        XCTAssertEqual(decoded.kind, .spawn)
        XCTAssertEqual(decoded.spawn, 17)
        XCTAssertEqual(decoded.authorityEpoch, 3)
        XCTAssertTrue(decoded.firstParty)
        XCTAssertEqual(decoded.approvedDeclarationsDigest, "approved")
        XCTAssertNil(try open(SubcClient(transport: routeTransport())).target)
    }

    func testReaderSkewIncompleteTargetIsUnmarked() throws {
        for key in target.keys {
            var incomplete = target
            incomplete.removeValue(forKey: key)
            XCTAssertNil(try open(SubcClient(transport: routeTransport(target: incomplete))).target, key)
        }
        for malformed: Any in [NSNull(), "future", ["first_party": 1]] {
            XCTAssertNil(try open(SubcClient(transport: routeTransport(target: malformed))).target)
        }
    }

    func testReaderSkewUnknownTargetKindCannotRetainSpawnOrMark() throws {
        for kind in ["future", "prefix", "unsupervised"] {
            var body = target
            body["kind"] = kind
            let decoded = try XCTUnwrap(try open(SubcClient(transport: routeTransport(target: body))).target)
            XCTAssertNotEqual(decoded.kind, .spawn)
            XCTAssertFalse(decoded.firstParty)
            XCTAssertNil(decoded.spawn)
            XCTAssertNil(decoded.authorityEpoch)
            XCTAssertNil(decoded.approvedDeclarationsDigest)
        }
    }

    func testReaderSkewTargetRejectsUnsafeSpawnAndEpoch() throws {
        for key in ["spawn", "authority_epoch"] {
            for value: Any in [MAX_ATTESTATION_INTEGER + 1, UInt64.max, -1, true, 1.25] {
                var body = target
                body[key] = value
                XCTAssertThrowsError(try open(SubcClient(transport: routeTransport(target: body))), "\(key)=\(value)")
                body.removeValue(forKey: "incarnation")
                XCTAssertThrowsError(try open(SubcClient(transport: routeTransport(target: body))))
            }
            var safe = target
            safe[key] = MAX_ATTESTATION_INTEGER
            XCTAssertNotNil(try open(SubcClient(transport: routeTransport(target: safe))).target)
        }
    }

    func testReaderSkewAuthorityChangedIsReopenable() throws {
        let transport = routeTransport()
        let client = SubcClient(transport: transport)
        let route = try open(client)
        transport.onWrite = { frame, transport in
            try transport.enqueue(frame, type: .push,
                                  json: ["op": "route.closed", "channels": [7], "module_id": "module",
                                         "reason": "authority_changed", "drained": true, "abandoned": 0], corr: 0)
            transport.bytes.append(try encodeFrame(ty: .goodbye, flags: 0, channel: route.channel,
                                                   epoch: route.epoch, corr: 0, body: Data()))
        }
        XCTAssertThrowsError(try client.callManagement(route: route, method: "read")) { error in
            XCTAssertEqual((error as? SubcError)?.closeReason?.rawValue, "authority_changed")
            XCTAssertEqual((error as? SubcError)?.closeReason?.mayReopen, true)
        }
        XCTAssertEqual(client.routeCloseReason(for: route)?.mayReopen, true)
        let unknown = try XCTUnwrap(RouteControlPush(body: Data(#"{"op":"route.closing","reason":"future"}"#.utf8)))
        XCTAssertFalse(unknown.reason.mayReopen)
    }

    func testReaderSkewStaleEpochRefusalDecodes() throws {
        let transport = ReaderTransport()
        transport.onWrite = { frame, transport in
            try transport.enqueue(frame, type: .error, json: ["code": "stale_authority_epoch", "message": "reopen"])
        }
        XCTAssertThrowsError(try open(SubcClient(transport: transport))) { error in
            XCTAssertEqual((error as? SubcError)?.code, "stale_authority_epoch")
            XCTAssertEqual((error as? SubcError)?.routeOpenMayRetry, true)
            XCTAssertFalse(error is RouteBusyError)
        }
        XCTAssertEqual(transport.writes.count, 1, "reader does not retry opens automatically")
    }

    func testReaderSkewRetryAdviceFollowsTheWholeRefusal() throws {
        func decoded(_ body: Data) throws -> SubcError {
            let transport = ReaderTransport()
            transport.onWrite = { frame, transport in
                transport.bytes.append(try encodeFrame(ty: .error, flags: 0, channel: 0, epoch: 0,
                                                       corr: frame.header.corr, body: body))
            }
            var refusal: SubcError?
            XCTAssertThrowsError(try open(SubcClient(transport: transport))) { refusal = $0 as? SubcError }
            return try XCTUnwrap(refusal)
        }
        let golden = URL(fileURLWithPath: #filePath)
            .appendingPathComponent("../../../../../crates/subc-protocol/tests/golden/error_body_role_not_provided.json")
            .standardizedFileURL
        let missingRole = try decoded(Data(contentsOf: golden))
        XCTAssertEqual(missingRole.code, "target_unavailable")
        XCTAssertEqual(missingRole.expectedBack, false)
        XCTAssertFalse(missingRole.routeOpenMayRetry)

        let serviceSample = URL(fileURLWithPath: #filePath)
            .appendingPathComponent("../../../../../vectors/service-causes-v1/part_switched_off.json")
            .standardizedFileURL
        let serviceBody = try Data(contentsOf: serviceSample)
        let serviceRefusal = try decoded(serviceBody)
        let sent = try XCTUnwrap(JSONSerialization.jsonObject(with: serviceBody) as? [String: Any])
        let retained = try JSONSerialization.jsonObject(with: XCTUnwrap(serviceRefusal.detail))
        XCTAssertEqual(retained as? NSDictionary, sent["detail"] as? NSDictionary)
        XCTAssertFalse(serviceRefusal.routeOpenMayRetry)

        for (code, detail, expectedBack, mayRetry) in [
            ("module_warming", ["expected_back": false], false, false),
            ("target_unavailable", nil, nil, true),
            ("target_unavailable", ["reason": "capacity"], nil, true),
            ("target_unavailable", ["expected_back": true], true, true),
            // Only the boolean false is a verdict.
            ("target_unavailable", ["expected_back": 0], nil, true),
            ("target_unavailable", ["expected_back": "false"], nil, true),
            ("target_unavailable", "expected_back", nil, true),
            // The verdict never makes another code retryable.
            ("future_code", ["expected_back": true], true, false),
        ] as [(String, Any?, Bool?, Bool)] {
            var body: [String: Any] = ["code": code, "message": "refused"]
            body["detail"] = detail
            let refusal = try decoded(JSONSerialization.data(withJSONObject: body))
            XCTAssertEqual(refusal.expectedBack, expectedBack, "\(body)")
            XCTAssertEqual(refusal.routeOpenMayRetry, mayRetry, "\(body)")
        }
    }

    private func negotiatedTransport(describe: @escaping (Frame, ReaderTransport) throws -> Void) -> ReaderTransport {
        let transport = ReaderTransport()
        var channel: UInt16 = 0
        transport.onWrite = { frame, transport in
            let body = try JSONSerialization.jsonObject(with: frame.body) as? [String: Any]
            if body?["op"] as? String == "server.describe" {
                try describe(frame, transport)
            } else {
                channel += 1
                try transport.enqueue(frame, json: ["route_channel": channel, "route_epoch": 1])
            }
        }
        return transport
    }

    func testReaderSkewCloseReasonsSentOnEveryNegotiatedOpen() throws {
        let transport = negotiatedTransport { frame, transport in
            try transport.enqueue(frame, json: [
                "capabilities": [ROUTE_CLOSE_REASONS_CAPABILITY], "pid": 4242, "uptime_ms": 90_123,
            ])
        }
        let client = SubcClient.connected(transport: transport)
        _ = try open(client)
        _ = try open(client)
        XCTAssertEqual(transport.writes.count, 3, "describe is cached per connection")
        for frame in transport.writes.dropFirst() {
            let body = try XCTUnwrap(try JSONSerialization.jsonObject(with: frame.body) as? [String: Any])
            XCTAssertEqual(body["accepts_close_reasons"] as? [String], ACCEPTED_ROUTE_CLOSE_REASONS)
            XCTAssertTrue((body["accepts_close_reasons"] as? [String] ?? []).contains("authority_changed"))
        }
    }

    func testReaderSkewCloseReasonsOmittedWithoutCapability() throws {
        for describe: [String: Any] in [[:], ["capabilities": []], ["capabilities": ["future/v1"]],
                                        ["capabilities": ROUTE_CLOSE_REASONS_CAPABILITY]] {
            let transport = negotiatedTransport { frame, transport in try transport.enqueue(frame, json: describe) }
            let client = SubcClient.connected(transport: transport)
            _ = try open(client)
            _ = try open(client)
            for frame in transport.writes.dropFirst() {
                let body = try XCTUnwrap(try JSONSerialization.jsonObject(with: frame.body) as? [String: Any])
                XCTAssertNil(body["accepts_close_reasons"])
            }
        }
    }

    func testReaderSkewDescribeFailuresDoNotCostConnection() throws {
        for failure in ["refused", "unparseable", "unreadable"] {
            let transport = negotiatedTransport { frame, transport in
                if failure == "refused" {
                    try transport.enqueue(frame, type: .error, json: ["code": "unknown_op"])
                } else if failure == "unparseable" {
                    transport.bytes.append(try encodeFrame(ty: .response, flags: 0, channel: 0, epoch: 0,
                                                           corr: frame.header.corr, body: Data("bad json".utf8)))
                }
            }
            let client = SubcClient.connected(transport: transport)
            XCTAssertFalse(transport.closed, failure)
            XCTAssertNil(transport.capabilityProbeDeadline, "probe budget must not leak into route I/O")
            XCTAssertEqual(try open(client).channel, 1, failure)
            let request = try XCTUnwrap(try JSONSerialization.jsonObject(with: transport.writes[1].body) as? [String: Any])
            XCTAssertNil(request["accepts_close_reasons"], failure)
        }
    }

    func testReaderSkewSilentDescribeIsBoundedAndLaterRouteStillOpens() throws {
        XCTAssertEqual(CAPABILITY_PROBE_TIMEOUT, 2)
        var sockets: [Int32] = [-1, -1]
        XCTAssertEqual(socketpair(AF_UNIX, SOCK_STREAM, 0, &sockets), 0)
        let transport = POSIXTransport(connectedSocket: sockets[0])
        let peer = sockets[1]
        let served = expectation(description: "route answered after silent describe")
        DispatchQueue.global().async {
            let server = POSIXTransport(connectedSocket: peer)
            defer { server.close(); served.fulfill() }
            do {
                let describe = try readFrame(from: server)
                let describeBody = try JSONSerialization.jsonObject(with: describe.body) as? [String: Any]
                XCTAssertEqual(describeBody?["op"] as? String, "server.describe")
                // Deliberately never answer describe. A later route request must
                // still arrive on this socket after the probe budget expires.
                let route = try readFrame(from: server)
                let body = try JSONSerialization.jsonObject(with: route.body) as? [String: Any]
                XCTAssertEqual(body?["op"] as? String, "route.open")
                XCTAssertNil(body?["accepts_close_reasons"])
                try server.writeAll(encodeFrame(ty: .response, flags: 0, channel: 0, epoch: 0,
                                                corr: route.header.corr,
                                                body: JSONSerialization.data(withJSONObject: ["route_channel": 1, "route_epoch": 1])))
            } catch { XCTFail("socket daemon failed: \(error)") }
        }
        let start = ProcessInfo.processInfo.systemUptime
        let client = SubcClient.connected(transport: transport)
        let elapsed = ProcessInfo.processInfo.systemUptime - start
        XCTAssertGreaterThanOrEqual(elapsed, CAPABILITY_PROBE_TIMEOUT - 0.1)
        // Poll's millisecond granularity and scheduler delay are not I/O budget.
        XCTAssertLessThan(elapsed, CAPABILITY_PROBE_TIMEOUT + 0.5)
        XCTAssertNil(transport.capabilityProbeDeadline)
        XCTAssertEqual(try open(client).channel, 1)
        client.close()
        wait(for: [served], timeout: 5)
    }

    func testReaderSkewPartialProbeFrameSurvivesTimeout() throws {
        let body = try JSONSerialization.data(withJSONObject: ["capabilities": [ROUTE_CLOSE_REASONS_CAPABILITY]])
        let frame = try encodeFrame(ty: .response, flags: 0, channel: 0, epoch: 0, corr: 1, body: body)
        for split in [FROZEN_PREFIX_LEN - 1, FROZEN_PREFIX_LEN + 2, HEADER_LEN + 2] {
            var sockets: [Int32] = [-1, -1]
            XCTAssertEqual(socketpair(AF_UNIX, SOCK_STREAM, 0, &sockets), 0)
            let transport = POSIXTransport(connectedSocket: sockets[0])
            let server = POSIXTransport(connectedSocket: sockets[1])
            defer { transport.close(); server.close() }
            try server.writeAll(Data(frame.prefix(split)))
            transport.capabilityProbeDeadline = ProcessInfo.processInfo.systemUptime + 0.01
            XCTAssertThrowsError(try readFrame(from: transport))
            transport.capabilityProbeDeadline = nil
            try server.writeAll(Data(frame.dropFirst(split)))
            let resumed = try readFrame(from: transport)
            XCTAssertEqual(resumed.body, body)
            XCTAssertEqual(resumed.header.corr, 1)
        }
    }

    func testReaderSkewCatalogWatchInitialAndCoalescedPushesCancel() throws {
        let transport = ReaderTransport()
        transport.onWrite = { frame, transport in
            guard frame.header.ty == .request else { return }
            let body = try JSONSerialization.jsonObject(with: frame.body) as? [String: Any]
            XCTAssertEqual(body?["op"] as? String, "catalog.watch")
            XCTAssertEqual(frame.header.channel, 0)
            XCTAssertEqual(frame.header.epoch, 0)
            // Ignore another request's event, then read the initial snapshot
            // and a coalesced advance without expecting a separate ACK.
            try transport.enqueue(frame, type: .streamData, json: ["op": "catalog.watch", "generation": 99], corr: 88)
            try transport.enqueue(frame, type: .response, json: ["op": "catalog.watch", "generation": 0])
            try transport.enqueue(frame, type: .streamData, json: ["op": "catalog.watch", "generation": UInt64.max])
        }
        var generations: [UInt64] = []
        try SubcClient(transport: transport).catalogWatch { generation in
            generations.append(generation)
            return generations.count < 2
        }
        XCTAssertEqual(generations, [0, UInt64.max])
        XCTAssertEqual(transport.writes.map(\.header.ty), [.request, .cancel])
        XCTAssertEqual(transport.writes[0].header.corr, transport.writes[1].header.corr)
        XCTAssertEqual(transport.writes[1].header.channel, 0)
    }

    func testReaderSkewCatalogWatchTerminalAndMalformedPushes() throws {
        let transport = ReaderTransport()
        transport.onWrite = { frame, transport in
            transport.bytes.append(try encodeFrame(ty: .streamEnd, flags: 0, channel: 0, epoch: 0,
                                                   corr: frame.header.corr, body: Data()))
        }
        try SubcClient(transport: transport).catalogWatch { _ in XCTFail("unexpected generation"); return true }
        XCTAssertEqual(transport.writes.count, 1, "a terminated watch does not need cancellation")
        for body in [#"{"op":"other","generation":1}"#, #"{"op":"catalog.watch","generation":true}"#,
                     #"{"op":"catalog.watch"}"#, #"{"op":"catalog.watch","generation":-1}"#] {
            XCTAssertThrowsError(try CatalogWatchEvent(body: Data(body.utf8)))
        }
    }

    func testReaderSkewExistingPublicCallShapesRemainUsable() throws {
        let makeError: (String) -> SubcError = SubcError.init(message:)
        XCTAssertEqual(makeError("legacy").message, "legacy")
        let client = SubcClient(transport: ReaderTransport())
        let list: (AdmissionClass) throws -> [CatalogEntry] = client.catalogList(admissionClass:)
        _ = list
    }
}
