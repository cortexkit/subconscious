import Foundation
import XCTest
@testable import SubcFed

final class FedCatalogProvidesTests: XCTestCase {
    private func provides(_ module: [String: Any]) throws -> Set<String>? {
        var module = module
        module["management"] = ["operations": [["name": "read", "kind": "query"]]]
        let frame = FedFrame(type: "catalog", fields: ["generation": .integer(1)],
                             body: try JSONSerialization.data(withJSONObject: ["modules": [module]]))
        return try FedCatalogCodec.parseRemote(frame: frame, peerIncarnation: "peer", peerFeatures: ["mgmt-v1"])
            .modules.first?.provides
    }

    /// The bodies that a computer sends to each kind of paired receiver, recorded from
    /// the module that connects paired computers. The recorded module has only a tool,
    /// so the test adds an operation to it: a module without one isn't listed.
    func testRecordedWordsAreRead() throws {
        let url = try XCTUnwrap(Bundle.module.url(forResource: "cases", withExtension: "json", subdirectory: "catalog-provides-v1"))
        let file = try XCTUnwrap(JSONSerialization.jsonObject(with: Data(contentsOf: url)) as? [String: Any])
        var read: [String: Set<String>] = [:]
        for item in try XCTUnwrap(file["cases"] as? [[String: Any]]) {
            let modules = try XCTUnwrap((item["body"] as? [String: Any])?["modules"] as? [[String: Any]])
            read[try XCTUnwrap(item["name"] as? String)] = try provides(XCTUnwrap(modules.first))
        }
        let words: Set = ["person-wrote/v1", "wake-agent/v1"]
        XCTAssertEqual(read, ["phone": words, "desktop_app": words, "computer": [], "module_without_words": []])
    }

    func testWhatIsNotAWordIsLeftOutAndKeepsTheModule() throws {
        for other in ["a/v1", 7, NSNull(), ["a/v1": true]] as [Any] {
            XCTAssertEqual(try provides(["module_id": "m", "provides": other]), [])
        }
        let mixed: [Any] = ["a/v1", "", "two words", "é/v1", String(repeating: "x", count: 129), 7, NSNull(), "a/v1", "b/v1"]
        XCTAssertEqual(try provides(["module_id": "m", "provides": mixed]), ["a/v1", "b/v1"])
        XCTAssertEqual(try provides(["module_id": "m", "provides": (0..<300).map { "w\($0)" }]), Set((0..<256).map { "w\($0)" }))
    }

    func testAnAppliedCatalogSaysNothingForAModuleItDoesNotList() {
        let catalog = FedRemoteCatalog(generation: 1, modules: [.init(moduleID: "m", operations: [], provides: ["a/v1"])], peerIncarnation: "peer")
        let applied = FedAppliedCatalog(stamp: .init(session: UUID(), generation: 1), catalog: catalog)
        XCTAssertEqual(applied.provides(moduleID: "m"), ["a/v1"])
        XCTAssertEqual(applied.provides(moduleID: "other"), [])
    }
}
