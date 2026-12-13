import Foundation
@testable import SeamKit

/// A tiny control-API server on a Unix socket, for client tests. It accepts
/// one connection at a time and hands the test the raw file descriptor.
///
/// Every call that waits on the socket is async and does its blocking on a
/// dispatch thread. A test must never block the Swift concurrency pool: it has
/// one thread per core (3 on a GitHub macOS runner), and a few tests parked in
/// accept() there starve the very client tasks they wait for, so the whole run
/// hangs.
final class FakeDaemon: @unchecked Sendable {
    let path: String
    private let listener: Int32
    private let lock = NSLock()
    private var conns: [Int32] = []

    init() {
        path = "/tmp/seamt-\(UInt32.random(in: 0...999_999)).sock"
        unlink(path)
        listener = socket(AF_UNIX, SOCK_STREAM, 0)
        var addr = sockaddr_un()
        addr.sun_family = sa_family_t(AF_UNIX)
        let bytes = Array(path.utf8)
        withUnsafeMutableBytes(of: &addr.sun_path) { dst in
            for (i, b) in bytes.enumerated() { dst[i] = b }
            dst[bytes.count] = 0
        }
        _ = withUnsafePointer(to: &addr) { p in
            p.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                bind(listener, $0, socklen_t(MemoryLayout<sockaddr_un>.size))
            }
        }
        listen(listener, 4)
    }

    /// Waits until the client connects.
    func accept(timeoutMS: Int32 = -1) async -> Int32 {
        await offPool { [self] in
            var pfd = pollfd(fd: listener, events: Int16(POLLIN), revents: 0)
            guard poll(&pfd, 1, timeoutMS) > 0 else { return -1 }
            let c = Foundation.accept(listener, nil, nil)
            lock.lock(); conns.append(c); lock.unlock()
            return c
        }
    }

    /// Reads one request line and returns its `id` and `cmd`.
    func readRequest(_ fd: Int32) async -> (id: Int, cmd: String)? {
        await offPool { Self.request(Self.readLine(fd)) }
    }

    /// Reads one request line and returns the whole object, or `.null`.
    func readObject(_ fd: Int32) async -> JSONValue {
        let line = await offPool { Self.readLine(fd) }
        return (try? JSONDecoder().decode(JSONValue.self, from: line)) ?? .null
    }

    func send(_ fd: Int32, _ text: String) {
        let data = Array(text.utf8)
        _ = data.withUnsafeBytes { write(fd, $0.baseAddress, $0.count) }
    }

    static let status = #"{"name":"mac","fingerprint":"ab","role":"source","input":false,"peers":[],"focus":{"where":"local","peer":null},"features":{"clipboard":true},"permissions":{}}"#

    /// Answers hello and subscribe like the real daemon.
    func handshake(_ fd: Int32) async {
        for _ in 0..<2 {
            guard let r = await readRequest(fd) else { return }
            if r.cmd == "hello" {
                send(fd, #"{"id":\#(r.id),"ok":true,"data":{"api":1,"app":"seam","version":"0.1.0","proto":3,"role":"source"}}"# + "\n")
            } else {
                send(fd, #"{"id":\#(r.id),"ok":true,"data":\#(Self.status)}"# + "\n")
            }
        }
    }

    func closeAll() {
        lock.lock(); defer { lock.unlock() }
        for c in conns { shutdown(c, SHUT_RDWR); close(c) }
        conns = []
        close(listener)
        unlink(path)
    }

    private static func readLine(_ fd: Int32) -> Data {
        var line = Data()
        var byte: UInt8 = 0
        while read(fd, &byte, 1) == 1 {
            if byte == 0x0A { break }
            line.append(byte)
        }
        return line
    }

    private static func request(_ line: Data) -> (id: Int, cmd: String)? {
        guard let obj = try? JSONSerialization.jsonObject(with: line) as? [String: Any],
              let id = obj["id"] as? Int, let cmd = obj["cmd"] as? String else { return nil }
        return (id, cmd)
    }
}

/// Runs a blocking call on a dispatch thread and waits for it without
/// holding a concurrency pool thread.
private func offPool<T: Sendable>(_ body: @escaping @Sendable () -> T) async -> T {
    await withCheckedContinuation { c in
        DispatchQueue.global().async { c.resume(returning: body()) }
    }
}
