import Darwin

/// Check the binary address that will be passed to connect, without DNS.
enum NumericSocketAddress {
    case ipv4(sockaddr_in)
    case ipv6(sockaddr_in6)

    init(host: String, port: UInt16, requireLocal: Bool) throws {
        if requireLocal, host.utf8.contains(0) { throw LocalEndpointError.nonNumericHost }

        var ipv4 = sockaddr_in()
        ipv4.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
        ipv4.sin_family = sa_family_t(AF_INET)
        ipv4.sin_port = port.bigEndian
        if inet_pton(AF_INET, host, &ipv4.sin_addr) == 1 {
            if requireLocal, UInt32(bigEndian: ipv4.sin_addr.s_addr) >> 24 != 127 {
                throw LocalEndpointError.nonLoopbackIPv4
            }
            self = .ipv4(ipv4)
            return
        }

        // The original, unrestricted transport supports numeric IPv4 only.
        guard requireLocal else { throw TransportError(message: "inet_pton failed for host \(host)") }
        var ipv6 = sockaddr_in6()
        ipv6.sin6_len = UInt8(MemoryLayout<sockaddr_in6>.size)
        ipv6.sin6_family = sa_family_t(AF_INET6)
        ipv6.sin6_port = port.bigEndian
        guard inet_pton(AF_INET6, host, &ipv6.sin6_addr) == 1 else {
            throw LocalEndpointError.nonNumericHost
        }
        let bytes = withUnsafeBytes(of: &ipv6.sin6_addr) { Array($0) }
        if bytes.prefix(10).allSatisfy({ $0 == 0 }), bytes[10] == 0xff, bytes[11] == 0xff {
            // Dial the embedded IPv4 address directly, independent of the OS's dual-stack policy.
            guard bytes[12] == 127 else { throw LocalEndpointError.nonLoopbackMappedIPv6 }
            withUnsafeMutableBytes(of: &ipv4.sin_addr) { $0.copyBytes(from: bytes.suffix(4)) }
            self = .ipv4(ipv4)
        } else {
            guard bytes.dropLast().allSatisfy({ $0 == 0 }), bytes.last == 1 else {
                throw LocalEndpointError.nonLoopbackIPv6
            }
            self = .ipv6(ipv6)
        }
    }

    var family: Int32 {
        switch self {
        case .ipv4: AF_INET
        case .ipv6: AF_INET6
        }
    }

    func withSockAddr<T>(_ body: (UnsafePointer<sockaddr>, socklen_t) -> T) -> T {
        switch self {
        case .ipv4(var address):
            withUnsafePointer(to: &address) {
                $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                    body($0, socklen_t(MemoryLayout<sockaddr_in>.size))
                }
            }
        case .ipv6(var address):
            withUnsafePointer(to: &address) {
                $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                    body($0, socklen_t(MemoryLayout<sockaddr_in6>.size))
                }
            }
        }
    }
}
