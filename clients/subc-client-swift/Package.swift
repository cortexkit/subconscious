// swift-tools-version:5.9
import PackageDescription

// Native Swift subc client. Byte-for-byte parity with @cortexkit/subc-client (TS)
// and subc-client-rs (Rust): the handshake proof construction, the 21-byte
// envelope layout, and the frame codec must produce identical bytes. This is the
// wire layer for native CortexKit apps (macOS first), so it is held to the same
// golden-vector parity bar as the other two clients.
//
// SubcFed implements the client/origin side of the fed-wire protocol and starts
// Noise handshakes for iOS 16+ and macOS 13+. It stays free of AppKit/UIKit and
// never listens on a socket; a remote-pair relay can carry the responder role.
let package = Package(
    name: "SubcClient",
    platforms: [
        .iOS(.v16),
        .macOS(.v13),
    ],
    products: [
        .library(name: "SubcClient", targets: ["SubcClient"]),
        .library(name: "SubcFed", targets: ["SubcFed"]),
        /// Test targets only. This product uses `@testable import SubcFed`, so
        /// it cannot compile when `SubcFed` is built without testing enabled.
        .library(name: "SubcFedTestSupport", targets: ["SubcFedTestSupport"]),
        // Shared alfonso-surface models (Ask/Board/Observe/Projects) with the
        // decode-tolerance discipline. Exported as a product so native apps
        // (iOS, GPUI) consume the models without forking them.
        .library(name: "SubcChatAskSupport", targets: ["SubcChatAskSupport"]),
        .executable(name: "subc-swift-probe", targets: ["SubcSwiftProbe"]),
    ],
    targets: [
        .target(name: "SubcClient"),
        .target(name: "SubcFed", resources: [.copy("Resources/bip39-english.txt")]),
        .target(name: "SubcFedTestSupport", dependencies: ["SubcFed"]),
        .target(name: "SubcChatAskSupport"),
        .executableTarget(name: "SubcSwiftProbe", dependencies: ["SubcClient"]),
        .testTarget(
            name: "SubcFedTests",
            dependencies: ["SubcFed"],
            resources: [
                .copy("Fixtures/fed-pairing-v1"), .copy("Fixtures/fed-pairing-v1.2"),
                .copy("Fixtures/remote-pairing-v1"),
                .copy("Fixtures/remote-pairing-v2"), .copy("Fixtures/remote-pairing-batch-v1"),
                .copy("Fixtures/account-deletion-v1"), .copy("Fixtures/account-key-v1"),
                .copy("Fixtures/catalog-provides-v1"),
            ]
        ),
        .testTarget(name: "SubcFedTestSupportTests", dependencies: ["SubcFedTestSupport", "SubcFed"]),
        .testTarget(
            name: "SubcClientTests",
            dependencies: ["SubcClient", "SubcChatAskSupport"],
            resources: [
                .copy("Fixtures/wire_vectors.json"),
                .copy("Fixtures/board-wire-fixtures-v1.json"),
                .copy("Fixtures/board-wire-v3.json"),
                .copy("Fixtures/board-versions-v3"),
                .copy("Fixtures/scope-describe-legacy.json"),
                .copy("Fixtures/scope-describe-with-deadline.json"),
                .copy("Fixtures/scope-describe-federated-agent.json"),
                .copy("Fixtures/scope-describe-federated-flow.json"),
                .copy("Fixtures/ask-form-v1"),
                .copy("Fixtures/ask-attachments-v1"),
                .copy("Fixtures/ask-thread-delivered-v1"),
                .copy("Fixtures/ask-keep-for-later-v1"),
                .copy("Fixtures/board-wait-root-v1"),
                .copy("board-wait-root-unknown-kind.json"),
            ]
        ),
    ]
)
