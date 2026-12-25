import XCTest

@testable import SubcFed

final class FedHelloAppVersionTests: XCTestCase {
    private func hello(_ policy: FedHelloPolicy) -> FedFrame {
        FedHelloCodec.buildLocalHello(
            policy: policy, incarnation: "11111111-1111-4111-8111-111111111111",
            ledgerEpoch: "phone-epoch", connectionAttemptID: nil
        )
    }

    func testAnOrdinaryHelloTellsTheAppsVersionOnlyIfItIsSet() throws {
        var policy = try FedHelloPolicy(deviceName: "Phone")
        XCTAssertNil(hello(policy).header["app_version"])
        policy.appVersion = try XCTUnwrap(FedAppVersion(version: "1.1", build: "553"))
        XCTAssertEqual(
            hello(policy).header["app_version"], .object(["version": .string("1.1"), "build": .string("553")])
        )
    }

    /// A computer takes only the members that it knows in a share hello.
    func testAShareHelloNeverTellsIt() throws {
        var policy = try FedHelloPolicy(deviceName: "Phone", features: [])
        let without = FedShareCodec.hello(policy: policy, incarnation: "i", ledgerEpoch: "e")
        policy.appVersion = FedAppVersion(version: "1.1", build: "553")
        XCTAssertEqual(FedShareCodec.hello(policy: policy, incarnation: "i", ledgerEpoch: "e"), without)
    }

    /// Connected Devices takes 1 to 32 of these characters. Anything else would be ignored there without a word.
    func testAVersionThatAComputerWouldIgnoreIsNone() {
        let longest = String(repeating: "9", count: 32)
        XCTAssertNotNil(FedAppVersion(version: "1.1-rc_2+7", build: longest))
        for bad in ["", longest + "9", "1.1 (553)", "1.1\n", "１", "1.1é"] {
            XCTAssertNil(FedAppVersion(version: bad, build: "553"), bad)
            XCTAssertNil(FedAppVersion(version: "1.1", build: bad), bad)
        }
    }
}
