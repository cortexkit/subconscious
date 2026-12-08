import Foundation
import XCTest

struct AccountDeletionRecording: Decodable {
    struct Sample: Decodable {
        struct Request: Decodable {
            let method: String
            let path: String
            let headers: [String: String]
            let body: String?
        }

        struct Reply: Decodable, Sendable {
            let status: Int
            let headers: [String: String]
            let body: String

            var data: Data { Data(body.utf8) }
        }

        let name: String
        let request: Request?
        let reply: Reply?
        let transport: String?
        let direction: String?
        let signingPublicKey: String?
        let body: String?

        enum CodingKeys: String, CodingKey {
            case name, request, reply, transport, direction, body
            case signingPublicKey = "signing_public_key"
        }
    }

    let cases: [Sample]

    static func load() throws -> Self {
        let url = try XCTUnwrap(Bundle.module.url(forResource: "rendezvous", withExtension: "json",
                                                  subdirectory: "account-deletion-v1"))
        return try JSONDecoder().decode(Self.self, from: Data(contentsOf: url))
    }

    func sample(_ name: String) throws -> Sample {
        let matches = cases.filter { $0.name == name }
        XCTAssertEqual(matches.count, 1, name)
        return try XCTUnwrap(matches.first, name)
    }
}
