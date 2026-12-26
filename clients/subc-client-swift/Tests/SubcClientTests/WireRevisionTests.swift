import Foundation
import XCTest
@testable import SubcClient

private enum TestTransportError: Error {
    case forcedReadFailure
    case insufficientBytes
}

private final class ScriptedTransport: Transport {
    private(set) var writes: [Data] = []
    private(set) var readSizes: [Int] = []
    private(set) var closeCount = 0
    var bytes: Data
    var failReadCalls: Set<Int> = []

    init(bytes: Data = Data()) {
        self.bytes = bytes
    }

    func append(_ data: Data) {
        bytes.append(data)
    }

    func writeAll(_ data: Data) throws {
        writes.append(data)
    }

    func readExact(_ n: Int) throws -> Data {
        readSizes.append(n)
        if failReadCalls.remove(readSizes.count) != nil {
            throw TestTransportError.forcedReadFailure
        }
        guard bytes.count >= n else { throw TestTransportError.insufficientBytes }
        let result = bytes.prefix(n)
        bytes.removeFirst(n)
        return Data(result)
    }

    func close() {
        closeCount += 1
    }
}

private func makeFrame(
    ty: FrameType,
    flags: UInt8 = 0,
    channel: UInt16,
    epoch: UInt32,
    corr: UInt64,
    json: Any? = nil
) throws -> Data {
    let body = try json.map { try JSONSerialization.data(withJSONObject: $0) } ?? Data()
    return try encodeFrame(
        ty: ty,
        flags: flags,
        channel: channel,
        epoch: epoch,
        corr: corr,
        body: body
    )
}

private func decodeWrittenFrame(_ data: Data) throws -> Frame {
    let header = try decodeHeader(Data(data.prefix(HEADER_LEN)))
    return Frame(header: header, body: Data(data.dropFirst(HEADER_LEN)))
}

private func assertDecodeError(
    _ expected: DecodeError,
    bytes: Data,
    file: StaticString = #filePath,
    line: UInt = #line
) {
    XCTAssertThrowsError(try decodeHeader(bytes), file: file, line: line) { error in
        XCTAssertEqual(error as? DecodeError, expected, file: file, line: line)
    }
}

final class EnvelopeRevisionTests: XCTestCase {
    func testHeaderLayoutEpochBoundariesAndAdmissionClasses() throws {
        let cases: [(UInt32, AdmissionClass, FrameType)] = [
            (0, .normal, .request),
            (1, .expedite, .streamData),
            (UInt32.max, .sheddable, .push),
        ]

        for (epoch, admissionClass, type) in cases {
            let channel: UInt16 = epoch == 0 ? 0 : 42
            let header = EnvelopeHeader(
                len: 0,
                ver: PROTOCOL_VERSION,
                ty: type,
                flags: buildFlags(
                    binary: false,
                    priority: .interactive,
                    last: false,
                    admissionClass: admissionClass
                ),
                channel: channel,
                epoch: epoch,
                corr: UInt64.max
            )
            let encoded = encodeHeader(header)
            XCTAssertEqual(encoded.count, 21)
            let epochBytes = withUnsafeBytes(of: epoch.littleEndian, Array.init)
            XCTAssertEqual(Array(encoded[9..<13]), epochBytes)
            let decoded = try decodeHeader(encoded)
            XCTAssertEqual(decoded, header)
            XCTAssertEqual(decoded.admissionClass, admissionClass)
        }
    }

    func testDecodeRejectsEveryV2TaxonomyCaseExactly() throws {
        assertDecodeError(.tooShortForPrefix(have: 4), bytes: Data(repeating: 0, count: 4))

        var unsupported = Data(repeating: 0, count: FROZEN_PREFIX_LEN)
        unsupported[4] = 1
        assertDecodeError(.unsupportedVersion(ver: 1), bytes: unsupported)

        var shortHeader = Data(repeating: 0, count: 17)
        shortHeader[4] = PROTOCOL_VERSION
        assertDecodeError(.tooShortForHeader(have: 17, need: HEADER_LEN), bytes: shortHeader)

        let valid = EnvelopeHeader(
            len: 0,
            ver: PROTOCOL_VERSION,
            ty: .response,
            flags: 0,
            channel: 9,
            epoch: 1,
            corr: 1
        )

        var bytes = encodeHeader(valid)
        bytes[5] = 255
        assertDecodeError(.unknownFrameType(byte: 255), bytes: bytes)

        bytes = encodeHeader(valid)
        bytes[6] = DAEMON_ORIGIN_FLAG
        let daemon = try decodeHeader(bytes)
        XCTAssertTrue(daemon.daemonOrigin)

        bytes = encodeHeader(valid)
        bytes[6] = SUBSCRIPTION_FLAG
        let subscription = try decodeHeader(bytes)
        XCTAssertEqual(subscription.flags & SUBSCRIPTION_FLAG, SUBSCRIPTION_FLAG)

        bytes = encodeHeader(valid)
        bytes[6] = 0b0000_0110
        assertDecodeError(.reservedPriorityBits(flags: 0b0000_0110), bytes: bytes)

        bytes = encodeHeader(valid)
        bytes[6] = 0b0011_0000
        assertDecodeError(.reservedAdmissionClass(flags: 0b0011_0000), bytes: bytes)

        bytes = encodeHeader(valid)
        bytes[6] = 0b0010_0000
        assertDecodeError(
            .sheddableIllegalFrameType(ty: .response, flags: 0b0010_0000),
            bytes: bytes
        )

        var control = valid
        control.channel = 0
        control.epoch = 1
        assertDecodeError(.nonzeroEpochOnControlChannel(epoch: 1), bytes: encodeHeader(control))

        var goodbye = valid
        goodbye.ty = .goodbye
        goodbye.len = 1
        assertDecodeError(.pureHeaderFrameWithBody(ty: .goodbye, len: 1), bytes: encodeHeader(goodbye))
    }

    func testPrefixFirstReaderRejectsStalePureHeaderPromptly() throws {
        var staleHeader = Data(repeating: 0, count: 17)
        staleHeader[4] = 1
        staleHeader[5] = FrameType.goodbye.rawValue
        let transport = ScriptedTransport(bytes: staleHeader)

        XCTAssertThrowsError(try readFrame(from: transport)) { error in
            XCTAssertEqual(error as? DecodeError, .unsupportedVersion(ver: 1))
        }
        XCTAssertEqual(transport.readSizes, [FROZEN_PREFIX_LEN])
        XCTAssertEqual(transport.bytes.count, 12)
    }

    func testBodyCapIsCheckedAfterPrefixBeforeHeaderOrAllocation() throws {
        var prefix = Data()
        withUnsafeBytes(of: UInt32(MAX_FRAME_BODY_LEN + 1).littleEndian) {
            prefix.append(contentsOf: $0)
        }
        prefix.append(PROTOCOL_VERSION)
        let transport = ScriptedTransport(bytes: prefix)

        XCTAssertThrowsError(try readFrame(from: transport)) { error in
            XCTAssertEqual(
                error as? FrameReadError,
                .bodyTooLarge(len: UInt32(MAX_FRAME_BODY_LEN + 1), max: MAX_FRAME_BODY_LEN)
            )
        }
        XCTAssertEqual(transport.readSizes, [FROZEN_PREFIX_LEN])
    }

    func testEncodeRejectsBodyAboveProtocolCap() {
        let bodyLength = MAX_FRAME_BODY_LEN + 1
        let body = Data(count: bodyLength)

        XCTAssertThrowsError(try encodeFrame(
            ty: .request,
            flags: 0,
            channel: 1,
            epoch: 1,
            corr: 1,
            body: body
        )) { error in
            XCTAssertEqual(
                error as? FrameEncodeError,
                .bodyTooLarge(len: bodyLength, max: MAX_FRAME_BODY_LEN)
            )
        }
    }

    func testEncodeAcceptsBodyAtProtocolCap() throws {
        let body = Data(count: MAX_FRAME_BODY_LEN)
        let encoded = try encodeFrame(
            ty: .request,
            flags: 0,
            channel: 1,
            epoch: 1,
            corr: 1,
            body: body
        )

        XCTAssertEqual(encoded.count, HEADER_LEN + MAX_FRAME_BODY_LEN)
        let header = try decodeHeader(Data(encoded.prefix(HEADER_LEN)))
        XCTAssertEqual(header.len, UInt32(MAX_FRAME_BODY_LEN))
    }

    // Production writers call `transport.writeAll(try encodeFrame(...))`, so a
    // refusal from encodeFrame means the transport never sees a byte. Each case
    // pairs the refused frame with a control that differs only in the offending
    // field, so the refusal is pinned to that one decode rule.
    private func assertEncodeRefusedBeforeWrite(
        ty: FrameType,
        flags: UInt8 = 0,
        channel: UInt16,
        epoch: UInt32,
        body: Data,
        expected: DecodeError,
        file: StaticString = #filePath,
        line: UInt = #line
    ) {
        let transport = ScriptedTransport()
        XCTAssertThrowsError(try transport.writeAll(try encodeFrame(
            ty: ty,
            flags: flags,
            channel: channel,
            epoch: epoch,
            corr: 1,
            body: body
        )), file: file, line: line) { error in
            XCTAssertEqual(error as? DecodeError, expected, file: file, line: line)
        }
        XCTAssertTrue(transport.writes.isEmpty, "a refused frame must write nothing", file: file, line: line)
    }

    func testEncodeRefusesPureHeaderTypeWithBody() throws {
        assertEncodeRefusedBeforeWrite(
            ty: .ping, channel: 0, epoch: 0, body: Data([1]),
            expected: .pureHeaderFrameWithBody(ty: .ping, len: 1)
        )
        XCTAssertNoThrow(try encodeFrame(ty: .request, flags: 0, channel: 0, epoch: 0, corr: 1, body: Data([1])))
    }

    func testEncodeRefusesNonzeroEpochOnControlChannel() throws {
        assertEncodeRefusedBeforeWrite(
            ty: .request, channel: 0, epoch: 1, body: Data(),
            expected: .nonzeroEpochOnControlChannel(epoch: 1)
        )
        XCTAssertNoThrow(try encodeFrame(ty: .request, flags: 0, channel: 7, epoch: 1, corr: 1, body: Data()))
    }

    func testEncodeRefusesSheddableAdmissionOnRequest() throws {
        let sheddable = buildFlags(binary: false, priority: .background, last: false, admissionClass: .sheddable)
        assertEncodeRefusedBeforeWrite(
            ty: .request, flags: sheddable, channel: 7, epoch: 1, body: Data(),
            expected: .sheddableIllegalFrameType(ty: .request, flags: sheddable)
        )
        XCTAssertNoThrow(try encodeFrame(ty: .push, flags: sheddable, channel: 7, epoch: 1, corr: 1, body: Data()))
    }

    func testOversizedBodyIsRefusedBeforeWrite() {
        let transport = ScriptedTransport()
        let bodyLength = MAX_FRAME_BODY_LEN + 1
        XCTAssertThrowsError(try transport.writeAll(try encodeFrame(
            ty: .request,
            flags: 0,
            channel: 1,
            epoch: 1,
            corr: 1,
            body: Data(count: bodyLength)
        ))) { error in
            XCTAssertEqual(error as? FrameEncodeError, .bodyTooLarge(len: bodyLength, max: MAX_FRAME_BODY_LEN))
        }
        XCTAssertTrue(transport.writes.isEmpty, "a refused frame must write nothing")
    }
}

final class ClientWireRevisionTests: XCTestCase {
    private func scopeDescribeGoldenReply(_ fixture: String) throws -> [String: Any] {
        let url = try XCTUnwrap(Bundle.module.url(forResource: fixture, withExtension: "json"))
        let body = try Data(contentsOf: url)
        let transport = ScriptedTransport()
        try transport.append(makeFrame(
            ty: .response, channel: 0, epoch: 0, corr: 1,
            json: ["route_channel": 12, "route_epoch": 1]
        ))
        // Feed the golden bytes through the client reader, not a test-only JSON decoder.
        try transport.append(encodeFrame(
            ty: .response, flags: 0, channel: 12, epoch: 1, corr: 2, body: body
        ))
        let client = SubcClient(transport: transport)
        let route = try client.routeOpenManagementSurface(
            moduleId: "module", projectRoot: "/tmp", harness: "test", session: "session"
        )
        let reply = try client.callManagement(
            route: route, method: "scope.describe",
            params: ["owner": ["kind": "reserved", "module_id": "prefrontal-core"], "ref": "head-1"]
        )
        XCTAssertTrue(transport.bytes.isEmpty)
        XCTAssertEqual(transport.writes.count, 2)
        let request = try decodeWrittenFrame(transport.writes[1])
        let payload = try XCTUnwrap(try JSONSerialization.jsonObject(with: request.body) as? [String: Any])
        XCTAssertEqual(payload["method"] as? String, "scope.describe")
        XCTAssertEqual(reply["op"] as? String, "scope.describe")
        XCTAssertEqual(reply["status"] as? String, "live")
        XCTAssertEqual((reply["scope_epoch"] as? NSNumber)?.uint64Value, 3)
        XCTAssertEqual(reply["daemon_incarnation"] as? String, "daemon-0001")
        XCTAssertEqual(reply["owner_synced"] as? Bool, true)
        XCTAssertEqual(reply["owner_configured"] as? Bool, true)
        return reply
    }

    func testScopeDescribeGoldenReplyPreservesDeadlineAndUnknownStampFields() throws {
        let reply = try scopeDescribeGoldenReply("scope-describe-with-deadline")
        let scope = try XCTUnwrap(reply["scope"] as? [String: Any])
        XCTAssertEqual(scope["ref"] as? String, "head-1")
        XCTAssertEqual((scope["scope_epoch"] as? NSNumber)?.uint64Value, 3)
        XCTAssertEqual((scope["expires_at_ms"] as? NSNumber)?.uint64Value, 1_725_000_030_000)
        let attributes = try XCTUnwrap(scope["attributes"] as? [String: Any])
        XCTAssertEqual(attributes["run_id"] as? String, "run:7")
        let extra = try XCTUnwrap(scope["future_stamp_field"] as? [String: Any])
        XCTAssertEqual(extra["enabled"] as? Bool, true)
    }

    func testScopeDescribeGoldenReplyPreservesFederatedDisplayNames() throws {
        for (kind, field, name) in [
            ("agent", "agent_name", "Remote Agent"),
            ("flow", "flow_name", "Remote Flow")
        ] {
            let reply = try scopeDescribeGoldenReply("scope-describe-federated-\(kind)")
            let scope = try XCTUnwrap(reply["scope"] as? [String: Any])
            let attributes = try XCTUnwrap(scope["attributes"] as? [String: Any])
            let facts = try XCTUnwrap(attributes["federated"] as? [String: Any])
            let claim = try XCTUnwrap(facts["remote_claim"] as? [String: Any])
            XCTAssertEqual(claim["kind"] as? String, kind)
            XCTAssertEqual(claim[field] as? String, name)
        }
    }

    func testScopeDescribeLegacyGoldenReplyHasNoDeadline() throws {
        let reply = try scopeDescribeGoldenReply("scope-describe-legacy")
        let scope = try XCTUnwrap(reply["scope"] as? [String: Any])
        XCTAssertEqual(scope["ref"] as? String, "head-1")
        XCTAssertNil(scope["expires_at_ms"])
        let attributes = try XCTUnwrap(scope["attributes"] as? [String: Any])
        XCTAssertEqual(attributes["run_id"] as? String, "run:7")
    }

    func testManagementStreamEndCompletesVoidReply() throws {
        let transport = ScriptedTransport()
        try transport.append(makeFrame(
            ty: .response, channel: 0, epoch: 0, corr: 1,
            json: ["route_channel": 12, "route_epoch": 1]
        ))
        // A different correlation must not complete this request.
        try transport.append(makeFrame(ty: .streamEnd, channel: 12, epoch: 1, corr: 99))
        try transport.append(makeFrame(ty: .streamEnd, channel: 12, epoch: 1, corr: 2))
        let client = SubcClient(transport: transport)
        let route = try client.routeOpenManagementSurface(
            moduleId: "module", projectRoot: "/tmp", harness: "test", session: "session"
        )
        XCTAssertTrue(try client.callManagement(route: route, method: "void.operation").isEmpty)
        XCTAssertTrue(transport.bytes.isEmpty)
    }

    func testControlStreamEndCompletesReply() throws {
        let transport = ScriptedTransport()
        try transport.append(makeFrame(
            ty: .streamEnd, channel: 0, epoch: 0, corr: 1, json: ["modules": []]
        ))
        let client = SubcClient(transport: transport)
        XCTAssertTrue(try client.catalogList().isEmpty)
        XCTAssertTrue(transport.bytes.isEmpty)
    }

    func testCatalogListReadsDisplayNameAndToleratesAbsence() throws {
        let transport = ScriptedTransport()
        try transport.append(makeFrame(
            ty: .response,
            channel: 0,
            epoch: 0,
            corr: 1,
            json: ["modules": [
                ["module_id": "named-provider", "display_name": "Routing", "roles": [], "control_ops": [], "future_field": true],
                ["module_id": "legacy-provider", "roles": [], "control_ops": []],
            ]]
        ))
        let modules = try SubcClient(transport: transport).catalogList()
        XCTAssertEqual(modules.count, 2)
        XCTAssertEqual(modules[0].displayName, "Routing")
        XCTAssertNil(modules[1].displayName)
    }

    func testCatalogListReadsModuleNameIconAndOperationMetadataAndToleratesAbsence() throws {
        let transport = ScriptedTransport()
        try transport.append(makeFrame(
            ty: .response, channel: 0, epoch: 0, corr: 1,
            json: ["modules": [
                ["module_id": "titled-provider", "roles": [], "control_ops": [],
                 "module_name": "Records Toolkit",
                 "icon": "file-text",
                 "operation_titles": ["records.list": "List records"],
                 "operation_groups": ["records": [
                    "title": "Manage records", "description": "Find and organize your saved records.",
                    "operations": ["records.list"], "future_field": true,
                 ]],
                 "operation_requires": ["records.list": ["media-provider/upload.begin"]]],
                ["module_id": "legacy-provider", "roles": [], "control_ops": []],
            ]]
        ))
        let modules = try SubcClient(transport: transport).catalogList()
        XCTAssertEqual(modules.count, 2)
        XCTAssertEqual(modules[0].moduleName, "Records Toolkit")
        XCTAssertNil(modules[1].moduleName)
        XCTAssertEqual(modules[0].icon, "file-text")
        XCTAssertNil(modules[1].icon)
        XCTAssertEqual(modules[0].operationTitles, ["records.list": "List records"])
        XCTAssertNil(modules[1].operationTitles)
        let group = try XCTUnwrap(modules[0].operationGroups?["records"])
        XCTAssertEqual(group.title, "Manage records")
        XCTAssertEqual(group.description, "Find and organize your saved records.")
        XCTAssertEqual(group.operations, ["records.list"])
        XCTAssertNil(modules[1].operationGroups)
        XCTAssertEqual(modules[0].operationRequires, ["records.list": ["media-provider/upload.begin"]])
        XCTAssertNil(modules[1].operationRequires)
    }

    func testCatalogListMirrorsOperationDeferral() throws {
        let transport = ScriptedTransport()
        try transport.append(makeFrame(
            ty: .response, channel: 0, epoch: 0, corr: 1,
            json: ["modules": [
                ["module_id": "provider", "roles": [], "control_ops": [],
                 "operation_deferral": ["tool:read": true, "management:reset": true]],
                ["module_id": "legacy", "roles": [], "control_ops": []],
            ]]
        ))
        let modules = try SubcClient(transport: transport).catalogList()
        XCTAssertEqual(modules[0].operationDeferral, ["tool:read": true, "management:reset": true])
        XCTAssertNil(modules[1].operationDeferral)
    }

    func testCatalogListReturnsDeclaredBusEvents() throws {
        let transport = ScriptedTransport()
        let schema: [String: Any] = [
            "type": "object", "properties": ["task_id": ["type": "string"]],
        ]
        try transport.append(makeFrame(
            ty: .response,
            channel: 0,
            epoch: 0,
            corr: 1,
            json: [
                "modules": [[
                    "module_id": "publisher",
                    "roles": [],
                    "control_ops": [],
                    "events": [
                        [
                            "name": "task_completed",
                            "version": 2,
                            "headers": ["project_id"],
                            "summary": "A task completed",
                            "body_schema": schema,
                        ],
                        ["name": "task_failed", "version": 1, "headers": []],
                    ],
                ]],
            ]
        ))

        let modules = try SubcClient(transport: transport).catalogList()
        XCTAssertEqual(modules.count, 1)
        XCTAssertEqual(modules[0].events?.count, 2)
        XCTAssertEqual(modules[0].events?[0].name, "task_completed")
        XCTAssertEqual(modules[0].events?[0].version, 2)
        XCTAssertEqual(modules[0].events?[0].headers, ["project_id"])
        XCTAssertEqual(modules[0].events?[0].summary, "A task completed")
        let bodySchema = try XCTUnwrap(modules[0].events?[0].bodySchema)
        XCTAssertEqual(bodySchema as NSDictionary, schema as NSDictionary)
        XCTAssertEqual(modules[0].events?[1].name, "task_failed")
        XCTAssertEqual(modules[0].events?[1].summary, nil)
        XCTAssertNil(modules[0].events?[1].bodySchema)
        XCTAssertNil(modules[0].richUi)
        XCTAssertNil(modules[0].roleDeclarations)
        XCTAssertNil(modules[0].nonceVerified)
    }

    func testCatalogListDecodesRichUiAndNonceVerificationFacts() throws {
        let transport = ScriptedTransport()
        try transport.append(makeFrame(
            ty: .response,
            channel: 0,
            epoch: 0,
            corr: 1,
            json: ["modules": [[
                "module_id": "provider",
                "roles": [],
                "control_ops": [],
                "rich_ui": [
                    "schema": "ckios.richui.manifest/1",
                    "manifest_digest": "sha256:\(String(repeating: "a", count: 64))",
                    "bytes": 4096,
                    "chunks": 4,
                ],
                "nonce_verified": true,
            ]]]
        ))

        let modules = try SubcClient(transport: transport).catalogList()
        XCTAssertEqual(modules.count, 1)
        XCTAssertEqual(modules[0].richUi?.schema, "ckios.richui.manifest/1")
        XCTAssertEqual(modules[0].richUi?.manifestDigest, "sha256:\(String(repeating: "a", count: 64))")
        XCTAssertEqual(modules[0].richUi?.bytes, 4096)
        XCTAssertEqual(modules[0].richUi?.chunks, 4)
        XCTAssertEqual(modules[0].nonceVerified, true)
    }

    func testCatalogListPreservesOpaqueRoleDeclarations() throws {
        let transport = ScriptedTransport()
        let declarations: [String: Any] = [
            "routing/v1": ["consumers": [["name": "chat", "default_demand": 2]]],
            "future/v2": ["unknown": [NSNull(), true, ["nested": "λ"]] as [Any]],
        ]
        try transport.append(makeFrame(
            ty: .response,
            channel: 0,
            epoch: 0,
            corr: 1,
            json: ["modules": [[
                "module_id": "provider",
                "roles": [],
                "control_ops": [],
                "role_declarations": declarations,
            ]]]
        ))

        let modules = try SubcClient(transport: transport).catalogList()
        let retained = try XCTUnwrap(modules[0].roleDeclarations as? [String: Any])
        XCTAssertEqual(retained as NSDictionary, declarations as NSDictionary)
    }

    func testStaleEpochIngressIsDroppedWithoutSettlingCurrentRequest() throws {
        let transport = ScriptedTransport()
        try transport.append(makeFrame(
            ty: .response,
            channel: 0,
            epoch: 0,
            corr: 1,
            json: ["op": "route.open", "route_channel": 7, "route_epoch": 2]
        ))
        try transport.append(makeFrame(
            ty: .goodbye,
            channel: 7,
            epoch: 1,
            corr: 0
        ))
        try transport.append(makeFrame(
            ty: .response,
            channel: 7,
            epoch: 1,
            corr: 2,
            json: ["result": ["stale": true]]
        ))
        try transport.append(makeFrame(
            ty: .response,
            channel: 7,
            epoch: 2,
            corr: 2,
            json: ["result": ["current": true]]
        ))
        let client = SubcClient(transport: transport)
        let route = try client.routeOpenManagementSurface(
            moduleId: "module",
            projectRoot: "/tmp",
            harness: "test",
            session: "session"
        )

        let reply = try client.callManagement(route: route, method: "test")
        let result = reply["result"] as? [String: Bool]
        XCTAssertEqual(result?["current"], true)
        XCTAssertNil(result?["stale"])
        XCTAssertEqual(client.droppedIngressFrames, 2)
    }

    func testRouteOpenRejectsNonIntegralBooleanAndOutOfRangeHandles() throws {
        let invalidBodies: [[String: Any]] = [
            ["route_channel": 1.5, "route_epoch": 3],
            ["route_channel": true, "route_epoch": 3],
            ["route_channel": 7, "route_epoch": 2.9],
            ["route_channel": Int(UInt16.max) + 1, "route_epoch": 3],
        ]

        for body in invalidBodies {
            let transport = ScriptedTransport()
            try transport.append(makeFrame(
                ty: .response,
                channel: 0,
                epoch: 0,
                corr: 1,
                json: body
            ))
            let client = SubcClient(transport: transport)

            XCTAssertThrowsError(try client.routeOpenManagementSurface(
                moduleId: "module",
                projectRoot: "/tmp",
                harness: "test",
                session: "session"
            ), "accepted invalid route.open body: \(body)")
        }

        let transport = ScriptedTransport()
        try transport.append(makeFrame(
            ty: .response,
            channel: 0,
            epoch: 0,
            corr: 1,
            json: ["route_channel": 7, "route_epoch": 3]
        ))
        let client = SubcClient(transport: transport)
        let route = try client.routeOpenManagementSurface(
            moduleId: "module",
            projectRoot: "/tmp",
            harness: "test",
            session: "session"
        )

        XCTAssertEqual(route.channel, 7)
        XCTAssertEqual(route.epoch, 3)
        try client.cancel(route: route, corr: 99)
        let cancel = try decodeWrittenFrame(transport.writes[1])
        XCTAssertEqual(cancel.header.ty, .cancel)
        XCTAssertEqual(cancel.header.channel, 7)
        XCTAssertEqual(cancel.header.epoch, 3)
    }

    func testStaleHandleFromAnotherConnectionEmitsNoFrame() throws {
        let firstTransport = ScriptedTransport()
        try firstTransport.append(makeFrame(
            ty: .response,
            channel: 0,
            epoch: 0,
            corr: 1,
            json: ["route_channel": 5, "route_epoch": 1]
        ))
        let firstClient = SubcClient(transport: firstTransport)
        let staleRoute = try firstClient.routeOpenManagementSurface(
            moduleId: "module",
            projectRoot: "/tmp",
            harness: "test",
            session: "session"
        )

        let secondTransport = ScriptedTransport()
        try secondTransport.append(makeFrame(
            ty: .response,
            channel: 0,
            epoch: 0,
            corr: 1,
            json: ["route_channel": 5, "route_epoch": 1]
        ))
        let secondClient = SubcClient(transport: secondTransport)
        let currentRoute = try secondClient.routeOpenManagementSurface(
            moduleId: "module",
            projectRoot: "/tmp",
            harness: "test",
            session: "session"
        )
        XCTAssertEqual(currentRoute.channel, staleRoute.channel)
        XCTAssertEqual(currentRoute.epoch, staleRoute.epoch)
        XCTAssertTrue(currentRoute != staleRoute)
        let writesBeforeStaleOperations = secondTransport.writes.count

        XCTAssertThrowsError(
            try secondClient.callManagement(route: staleRoute, method: "must.not.send")
        ) { error in
            XCTAssertEqual(error as? ClientLocalError, .staleConnectionToken)
        }
        XCTAssertThrowsError(try secondClient.cancel(route: staleRoute, corr: 99)) { error in
            XCTAssertEqual(error as? ClientLocalError, .staleConnectionToken)
        }
        XCTAssertThrowsError(try secondClient.closeRoute(staleRoute)) { error in
            XCTAssertEqual(error as? ClientLocalError, .staleConnectionToken)
        }
        XCTAssertEqual(secondTransport.writes.count, writesBeforeStaleOperations)
    }

    func testLateSuccessfulRouteOpenIsClosedWithReturnedEpoch() throws {
        let transport = ScriptedTransport()
        transport.failReadCalls = [1]
        let client = SubcClient(transport: transport)

        XCTAssertThrowsError(try client.routeOpenManagementSurface(
            moduleId: "module",
            projectRoot: "/tmp",
            harness: "test",
            session: "session"
        ))

        try transport.append(makeFrame(
            ty: .response,
            channel: 0,
            epoch: 0,
            corr: 1,
            json: ["route_channel": 12, "route_epoch": 44]
        ))
        try transport.append(makeFrame(
            ty: .response,
            channel: 0,
            epoch: 0,
            corr: 2,
            json: ["modules": []]
        ))

        let modules = try client.catalogList()
        XCTAssertTrue(modules.isEmpty)
        XCTAssertEqual(transport.writes.count, 3)
        let goodbye = try decodeWrittenFrame(transport.writes[2])
        XCTAssertEqual(goodbye.header.ty, .goodbye)
        XCTAssertEqual(goodbye.header.channel, 12)
        XCTAssertEqual(goodbye.header.epoch, 44)
        XCTAssertEqual(goodbye.header.corr, 0)
    }

    func testAdmissionClassStampedAndIllegalRequestRejectedLocally() throws {
        let transport = ScriptedTransport()
        try transport.append(makeFrame(
            ty: .response,
            channel: 0,
            epoch: 0,
            corr: 1,
            json: ["modules": []]
        ))
        let client = SubcClient(transport: transport)

        _ = try client.catalogList(admissionClass: .expedite)
        let expedited = try decodeWrittenFrame(transport.writes[0])
        XCTAssertEqual((expedited.header.flags >> 4) & 0b11, AdmissionClass.expedite.rawValue)

        XCTAssertThrowsError(try client.catalogList(admissionClass: .sheddable)) { error in
            XCTAssertEqual(
                error as? ClientLocalError,
                .illegalAdmissionClass(.sheddable, .request)
            )
        }
        XCTAssertEqual(transport.writes.count, 1)
    }

    func testRunSessionTurnCleansRoutesAfterEachTurn() throws {
        let transport = ScriptedTransport()
        let client = SubcClient(transport: transport)

        func appendTurn(
            commandChannel: UInt16,
            subscribeChannel: UInt16,
            commandOpenCorr: UInt64,
            subscribeOpenCorr: UInt64,
            subscribeCorr: UInt64,
            sendCorr: UInt64,
            walSeq: Int,
            streamEnds: Bool = false
        ) throws {
            try transport.append(makeFrame(
                ty: .response,
                channel: 0,
                epoch: 0,
                corr: commandOpenCorr,
                json: ["route_channel": commandChannel, "route_epoch": 1]
            ))
            try transport.append(makeFrame(
                ty: .response,
                channel: 0,
                epoch: 0,
                corr: subscribeOpenCorr,
                json: ["route_channel": subscribeChannel, "route_epoch": 1]
            ))
            try transport.append(makeFrame(
                ty: .response,
                channel: commandChannel,
                epoch: 1,
                corr: sendCorr,
                json: ["result": ["state": "active", "run_id": "run-\(walSeq)"]]
            ))
            if streamEnds {
                try transport.append(makeFrame(
                    ty: .streamEnd,
                    channel: subscribeChannel,
                    epoch: 1,
                    corr: subscribeCorr
                ))
            } else {
                try transport.append(makeFrame(
                    ty: .streamData,
                    channel: subscribeChannel,
                    epoch: 1,
                    corr: subscribeCorr,
                    json: [
                        "kind": "control",
                        "cursor": ["wal_seq": walSeq, "sub_index": 0],
                        "unit": ["type": "run_finished", "run_id": "run-\(walSeq)", "reason": "completed"],
                    ]
                ))
            }
        }

        try appendTurn(
            commandChannel: 10,
            subscribeChannel: 11,
            commandOpenCorr: 1,
            subscribeOpenCorr: 2,
            subscribeCorr: 3,
            sendCorr: 4,
            walSeq: 1
        )
        let firstCursor = try client.runSessionTurn(
            moduleId: "broca",
            projectRoot: "/tmp",
            harness: "test",
            session: "session",
            prompt: "first",
            provider: "provider",
            model: "model"
        ) { _ in }
        XCTAssertEqual(firstCursor?.walSeq, 1)
        guard transport.writes.count == 7 else {
            XCTFail("completed turn should write four requests followed by CANCEL and two GOODBYEs")
            return
        }
        let firstCleanup = try transport.writes[4...6].map(decodeWrittenFrame)
        XCTAssertEqual(firstCleanup.map(\.header.ty), [.cancel, .goodbye, .goodbye])
        XCTAssertEqual(firstCleanup.map(\.header.channel), [11, 10, 11])
        XCTAssertEqual(firstCleanup.map(\.header.corr), [3, 0, 0])

        try appendTurn(
            commandChannel: 12,
            subscribeChannel: 13,
            commandOpenCorr: 5,
            subscribeOpenCorr: 6,
            subscribeCorr: 7,
            sendCorr: 8,
            walSeq: 2,
            streamEnds: true
        )
        XCTAssertThrowsError(try client.runSessionTurn(
            moduleId: "broca",
            projectRoot: "/tmp",
            harness: "test",
            session: "session",
            prompt: "second",
            provider: "provider",
            model: "model"
        ) { _ in })
        guard transport.writes.count == 13 else {
            XCTFail("a turn whose stream ended should independently release its two new routes")
            return
        }
        let secondCleanup = try transport.writes[11...12].map(decodeWrittenFrame)
        XCTAssertEqual(secondCleanup.map(\.header.ty), [.goodbye, .goodbye])
        XCTAssertEqual(secondCleanup.map(\.header.channel), [12, 13])
        XCTAssertEqual(secondCleanup.map(\.header.corr), [0, 0])
    }

    /// Runs one turn against frames that are all there from the start: the two
    /// opened routes, then `frames`. The first subscription has corr 3, the send 4.
    private func scriptedTurn(
        fromCursor: SubscribeCursor? = nil, _ frames: [Data]
    ) throws -> (cursor: SubscribeCursor?, events: [SessionEvent], transport: ScriptedTransport) {
        let transport = ScriptedTransport()
        for (corr, channel) in [(1, 10), (2, 11)] as [(UInt64, UInt16)] {
            try transport.append(makeFrame(ty: .response, channel: 0, epoch: 0, corr: corr,
                                           json: ["route_channel": channel, "route_epoch": 1]))
        }
        frames.forEach(transport.append)
        var events: [SessionEvent] = []
        let cursor = try SubcClient(transport: transport).runSessionTurn(
            moduleId: "broca", projectRoot: "/tmp", harness: "test", session: "session",
            prompt: "new", provider: "provider", model: "model", fromCursor: fromCursor
        ) { events.append($0) }
        return (cursor, events, transport)
    }

    private func sendReply(_ result: [String: Any]) throws -> Data {
        try makeFrame(ty: .response, channel: 10, epoch: 1, corr: 4, json: ["result": result])
    }

    private func turnEvent(_ walSeq: Int, _ unit: [String: Any], corr: UInt64 = 3) throws -> Data {
        try makeFrame(ty: .streamData, channel: 11, epoch: 1, corr: corr, json: [
            "kind": "control", "cursor": ["wal_seq": walSeq, "sub_index": 0], "unit": unit,
        ])
    }

    func testRunSessionTurnReturnsOnlyAtTheEndOfItsOwnRun() throws {
        let older = [
            try turnEvent(1, ["type": "run_started", "run_id": "old"]),
            try turnEvent(2, ["type": "run_finished", "run_id": "old", "reason": "completed"]),
        ]
        let active = try sendReply(["state": "active", "run_id": "new"])
        let started = try turnEvent(3, ["type": "run_started", "run_id": "new"])
        let finished = try turnEvent(4, ["type": "run_finished", "run_id": "new", "reason": "completed"])
        // Older histories have ends without a run id.
        let namelessEnd = try turnEvent(4, ["type": "run_finished", "reason": "completed"])
        let histories: [[Data]] = [
            older + [active, started, finished],
            [active] + older + [started, finished],
            // Everything can be there before the reply that names the run.
            older + [started, finished, active],
            older + [active, started, namelessEnd],
        ]
        for frames in histories {
            let turn = try scriptedTurn(frames)
            XCTAssertEqual(turn.cursor?.walSeq, 4)
            XCTAssertEqual(turn.events.map(\.walSeq), [1, 2, 3, 4])
            XCTAssertTrue(turn.transport.bytes.isEmpty)
        }
    }

    func testRunSessionTurnFollowsAQueuedPromptToItsRun() throws {
        let turn = try scriptedTurn([
            sendReply(["state": "pending", "submission_id": "queued"]),
            turnEvent(1, ["type": "run_finished", "run_id": "ahead", "reason": "completed"]),
            turnEvent(2, ["type": "run_started", "run_id": "other", "submission_id": "before"]),
            turnEvent(3, ["type": "run_finished", "run_id": "other", "reason": "completed"]),
            turnEvent(4, ["type": "run_started", "run_id": "new", "submission_id": "queued"]),
            turnEvent(5, ["type": "run_finished", "run_id": "new", "reason": "completed"]),
        ])
        XCTAssertEqual(turn.cursor?.walSeq, 5)
        XCTAssertTrue(turn.transport.bytes.isEmpty)
    }

    func testRunSessionTurnReturnsWhenItsRunEndedBeforeTheCursor() throws {
        // A resent prompt: the stream after the cursor never has the run's end.
        let turn = try scriptedTurn(fromCursor: (walSeq: 2, subIndex: 0), [
            turnEvent(3, ["type": "status", "run_id": "new"]),
            sendReply(["state": "finished", "run_id": "new", "reason": "completed"]),
            turnEvent(1, ["type": "run_started", "run_id": "new"], corr: 5),
            turnEvent(2, ["type": "run_finished", "run_id": "new", "reason": "completed"], corr: 5),
        ])
        XCTAssertEqual(turn.cursor?.walSeq, 3)
        XCTAssertEqual(turn.events.map(\.walSeq), [3], "events up to the cursor aren't reported again")
        let requests = try turn.transport.writes.map(decodeWrittenFrame)
        XCTAssertEqual(requests[4].header.ty, .cancel)
        XCTAssertEqual(requests[4].header.corr, 3)
        let again = try XCTUnwrap(try JSONSerialization.jsonObject(with: requests[5].body) as? [String: Any])
        XCTAssertEqual((again["params"] as? [String: Any])?["from"] as? String, "start")
        XCTAssertTrue(turn.transport.bytes.isEmpty)
    }

    func testRunSessionTurnFindsANamelessEndOfARunThatStartedBeforeTheCursor() throws {
        // A resent prompt whose run is still active: only the start before the
        // cursor says that the end without a run id is this run's.
        let turn = try scriptedTurn(fromCursor: (walSeq: 1, subIndex: 0), [
            sendReply(["state": "active", "run_id": "new"]),
            turnEvent(2, ["type": "status", "run_id": "new"]),
            turnEvent(3, ["type": "run_finished", "reason": "completed"]),
            turnEvent(1, ["type": "run_started", "run_id": "new"], corr: 5),
            turnEvent(2, ["type": "status", "run_id": "new"], corr: 5),
            turnEvent(3, ["type": "run_finished", "reason": "completed"], corr: 5),
        ])
        XCTAssertEqual(turn.cursor?.walSeq, 3)
        XCTAssertEqual(turn.events.map(\.walSeq), [2, 3], "nothing is reported twice")
        XCTAssertTrue(turn.transport.bytes.isEmpty)
    }

    func testRunSessionTurnReportsAStreamThatEndsBeforeItsRun() throws {
        let older = try turnEvent(1, ["type": "assistant_message", "message": ["content": [["type": "text", "text": "old"]]]])
        let started = try turnEvent(2, ["type": "run_started", "run_id": "new"])
        let finished = try turnEvent(3, ["type": "run_finished", "run_id": "new", "reason": "completed"])
        let streamEnd = try makeFrame(ty: .streamEnd, channel: 11, epoch: 1, corr: 3)
        let active = try sendReply(["state": "active", "run_id": "new"])
        for frames in [[older, active, started, streamEnd], [older, streamEnd, active]] {
            XCTAssertThrowsError(try scriptedTurn(frames)) {
                XCTAssertTrue(($0 as? SubcError)?.message.contains("ended before the run finished") == true, "\($0)")
            }
        }

        // A refused prompt stays the reason when the stream ends first.
        let refused = try makeFrame(ty: .error, channel: 10, epoch: 1, corr: 4, json: ["code": "model_unknown"])
        XCTAssertThrowsError(try scriptedTurn([older, streamEnd, refused])) {
            XCTAssertEqual(($0 as? SubcError)?.code, "model_unknown")
        }

        // The run was over, and only the reply that names it came after the stream.
        let turn = try scriptedTurn([older, started, finished, streamEnd, active])
        XCTAssertEqual(turn.cursor?.walSeq, 3)
        XCTAssertTrue(turn.transport.bytes.isEmpty)
    }

    func testRunSessionTurnRefusesASendReplyThatNamesNoRun() throws {
        XCTAssertThrowsError(try scriptedTurn([sendReply([:])])) { XCTAssertTrue($0 is SubcError) }
    }

    func testCorrelationMaxEmittedOnceThenConnectionCloses() throws {
        let transport = ScriptedTransport()
        try transport.append(makeFrame(
            ty: .response,
            channel: 0,
            epoch: 0,
            corr: UInt64.max,
            json: ["modules": []]
        ))
        let client = SubcClient(transport: transport, nextCorr: UInt64.max)

        _ = try client.catalogList()
        let first = try decodeWrittenFrame(transport.writes[0])
        XCTAssertEqual(first.header.corr, UInt64.max)
        XCTAssertThrowsError(try client.catalogList()) { error in
            XCTAssertEqual(error as? ClientLocalError, .correlationExhausted)
        }
        XCTAssertEqual(transport.writes.count, 1)
        XCTAssertEqual(transport.closeCount, 1)
    }
}
