import Foundation

public enum ControlError: Error, LocalizedError, Sendable {
    case notConnected
    case timedOut
    case daemon(String)
    case badReply

    public var errorDescription: String? {
        switch self {
        case .notConnected: "The Seam daemon is not connected."
        case .timedOut: "The Seam daemon did not answer in time."
        case .daemon(let m): m
        case .badReply: "Unreadable reply from the Seam daemon."
        }
    }
}

public enum ControlEvent: Sendable {
    /// Connected and subscribed. Carries the daemon's `hello` and first status.
    case connected(Hello?, Status)
    case status(Status)
    case pair(PairState)
    /// The clipboard history changed.
    case clipHistory(ClipHistory)
    /// Audio modes, routing or call state changed.
    case audio(AudioState)
    case disconnected
}

private struct Envelope: Decodable {
    var id: Int?
    var ok: Bool?
    var error: String?
    var event: ControlEvent?
    var data: JSONValue?

    private enum CodingKeys: CodingKey { case id, ok, error, event, data }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        // Decode pushes directly. Routing them through JSONValue used to
        // parse, re-encode and parse the entire display layout on each tick.
        if let name = try c.decodeIfPresent(String.self, forKey: .event) {
            switch name {
            case "status": event = .status(try c.decode(Status.self, forKey: .data))
            case "pair": event = .pair(try c.decode(PairState.self, forKey: .data))
            case "clip_history": event = .clipHistory(try c.decode(ClipHistory.self, forKey: .data))
            case "audio": event = .audio(try c.decode(AudioState.self, forKey: .data))
            default: break
            }
        } else {
            id = try c.decodeIfPresent(Int.self, forKey: .id)
            ok = try c.decodeIfPresent(Bool.self, forKey: .ok)
            error = try c.decodeIfPresent(String.self, forKey: .error)
            data = try c.decodeIfPresent(JSONValue.self, forKey: .data)
        }
    }
}

/// A connected Unix socket. The reader thread is the only thing that closes
/// the descriptor; every other user takes the lock and checks it is still open.
final class ControlSocket: @unchecked Sendable {
    private let lock = NSLock()
    private var fd: Int32

    init(fd: Int32) { self.fd = fd }

    /// Writes all of `data`, giving up if the peer stalls for 2 s.
    func write(_ data: Data) -> Bool {
        lock.lock()
        defer { lock.unlock() }
        guard fd >= 0 else { return false }
        return data.withUnsafeBytes { buf -> Bool in
            var sent = 0
            while sent < buf.count {
                var pfd = pollfd(fd: fd, events: Int16(POLLOUT), revents: 0)
                guard poll(&pfd, 1, 2000) > 0 else { return false }
                let n = send(fd, buf.baseAddress! + sent, buf.count - sent, MSG_DONTWAIT)
                if n < 0 { if errno == EAGAIN || errno == EINTR { continue }; return false }
                sent += n
            }
            return true
        }
    }

    /// Wakes the reader so it sees EOF. Does not close.
    func shutdownNow() {
        lock.lock()
        defer { lock.unlock() }
        if fd >= 0 { shutdown(fd, SHUT_RDWR) }
    }

    /// Reader thread only.
    fileprivate func closeFromReader() {
        lock.lock()
        defer { lock.unlock() }
        if fd >= 0 { close(fd); fd = -1 }
    }

    fileprivate var readFD: Int32 { fd }

    static func connect(path: String) -> ControlSocket? {
        var addr = sockaddr_un()
        addr.sun_family = sa_family_t(AF_UNIX)
        let bytes = Array(path.utf8)
        guard bytes.count < MemoryLayout.size(ofValue: addr.sun_path) else { return nil }
        withUnsafeMutableBytes(of: &addr.sun_path) { dst in
            for (i, b) in bytes.enumerated() { dst[i] = b }
            dst[bytes.count] = 0
        }
        let sock = socket(AF_UNIX, SOCK_STREAM, 0)
        guard sock >= 0 else { return nil }
        var one: Int32 = 1
        setsockopt(sock, SOL_SOCKET, SO_NOSIGPIPE, &one, socklen_t(MemoryLayout<Int32>.size))
        let rc = withUnsafePointer(to: &addr) { p in
            p.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                Foundation.connect(sock, $0, socklen_t(MemoryLayout<sockaddr_un>.size))
            }
        }
        if rc != 0 { close(sock); return nil }
        return ControlSocket(fd: sock)
    }

    /// Reads newline-delimited lines on a dedicated thread, then closes the
    /// descriptor and finishes the stream.
    func lines() -> AsyncStream<String> {
        AsyncStream { cont in
            let thread = Thread { [self] in
                let fd = readFD
                var buffered = Data()
                var chunk = [UInt8](repeating: 0, count: 16 * 1024)
                outer: while true {
                    let n = read(fd, &chunk, chunk.count)
                    if n < 0 && errno == EINTR { continue }
                    if n <= 0 { break }
                    buffered.append(chunk, count: n)
                    while let nl = buffered.firstIndex(of: 0x0A) {
                        let lineData = buffered[buffered.startIndex..<nl]
                        buffered.removeSubrange(buffered.startIndex...nl)
                        if let s = String(data: lineData, encoding: .utf8), !s.isEmpty { cont.yield(s) }
                    }
                    if buffered.count > 1 << 20 { break outer }
                }
                closeFromReader()
                cont.finish()
            }
            thread.name = "seam.control.reader"
            thread.start()
            cont.onTermination = { [self] _ in shutdownNow() }
        }
    }
}

/// Client for the local control API (docs/CONTROL.md): JSON lines over a Unix
/// socket. `run` connects, subscribes, and reconnects whenever the daemon
/// goes away or restarts. All events come out of one ordered stream, `events`.
/// Commands made while disconnected fail fast; each one times out.
public actor ControlClient {
    public nonisolated let events: AsyncStream<ControlEvent>
    private let continuation: AsyncStream<ControlEvent>.Continuation
    private let socketPath: String
    private let requestTimeout: Duration
    private var socket: ControlSocket?
    private var nextID = 1
    private var pending: [Int: CheckedContinuation<JSONValue, Error>] = [:]
    private var helloID: Int?
    private var subscribeID: Int?
    private var subscriptionTimeout: Task<Void, Never>?
    private var hello: Hello?
    private var announcedDown = false

    public init(socketPath: String, requestTimeout: Duration = .seconds(5)) {
        self.socketPath = socketPath
        self.requestTimeout = requestTimeout
        (events, continuation) = AsyncStream.makeStream(of: ControlEvent.self, bufferingPolicy: .unbounded)
    }

    /// Runs until cancelled.
    public func run() async {
        while !Task.isCancelled {
            if let sock = ControlSocket.connect(path: socketPath) {
                await session(sock)
            } else {
                announceDown()
            }
            try? await Task.sleep(for: .seconds(1))
        }
        continuation.finish()
    }

    private func announceDown() {
        if !announcedDown {
            announcedDown = true
            continuation.yield(.disconnected)
        }
    }

    private func session(_ sock: ControlSocket) async {
        hello = nil
        let lines = sock.lines()
        // Both are sent before any reply is read; replies are handled in the
        // read loop below, so `.connected` lands in order with later events.
        helloID = await sendUntracked("hello", on: sock)
        subscribeID = await sendUntracked("subscribe", on: sock)
        // A listener can accept the socket and then never answer. Only make
        // it available to commands after we have a usable subscription.
        subscriptionTimeout = Task { [requestTimeout] in
            do { try await Task.sleep(for: requestTimeout) } catch { return }
            if !Task.isCancelled { sock.shutdownNow() }
        }
        for await line in lines { handle(line, on: sock) }
        subscriptionTimeout?.cancel()
        subscriptionTimeout = nil
        socket = nil
        helloID = nil
        subscribeID = nil
        let waiting = pending
        pending = [:]
        for (_, cont) in waiting { cont.resume(throwing: ControlError.notConnected) }
        announceDown()
    }

    private func handle(_ line: String, on sock: ControlSocket) {
        guard let env = try? JSONDecoder().decode(Envelope.self, from: Data(line.utf8)) else { return }
        if let event = env.event {
            if socket != nil { continuation.yield(event) }
            return
        }
        guard let id = env.id else { return }
        if id == helloID {
            helloID = nil
            hello = try? env.data?.decode(Hello.self)
        } else if id == subscribeID {
            subscribeID = nil
            subscriptionTimeout?.cancel()
            guard env.ok == true, let st = try? env.data?.decode(Status.self) else {
                sock.shutdownNow()
                return
            }
            socket = sock
            announcedDown = false
            continuation.yield(.connected(hello, st))
        } else if let cont = pending.removeValue(forKey: id) {
            if env.ok == true {
                cont.resume(returning: env.data ?? .null)
            } else {
                cont.resume(throwing: ControlError.daemon(env.error ?? "request failed"))
            }
        }
        // Replies with an unknown id are dropped.
    }

    private func encode(_ cmd: String, _ params: [String: JSONValue], id: Int) throws -> Data {
        var obj = params
        obj["cmd"] = .string(cmd)
        obj["id"] = .number(Double(id))
        var data = try JSONEncoder().encode(JSONValue.object(obj))
        data.append(0x0A)
        return data
    }

    private func sendUntracked(_ cmd: String, on sock: ControlSocket) async -> Int? {
        let id = nextID
        nextID += 1
        guard let data = try? encode(cmd, [:], id: id) else { return nil }
        let ok = await Task.detached { sock.write(data) }.value
        if !ok { sock.shutdownNow(); return nil }
        return id
    }

    /// Sends one command and waits for its reply `data`, up to the timeout.
    @discardableResult
    public func request(_ cmd: String, _ params: [String: JSONValue] = [:]) async throws -> JSONValue {
        guard let sock = socket else { throw ControlError.notConnected }
        let id = nextID
        nextID += 1
        let data = try encode(cmd, params, id: id)
        let timeout = requestTimeout
        return try await withCheckedThrowingContinuation { cont in
            pending[id] = cont
            Task { [weak self] in
                try? await Task.sleep(for: timeout)
                await self?.expire(id)
            }
            Task { [weak self] in
                let ok = await Task.detached { sock.write(data) }.value
                if !ok {
                    sock.shutdownNow()
                    await self?.fail(id, ControlError.notConnected)
                }
            }
        }
    }

    private func expire(_ id: Int) { fail(id, ControlError.timedOut) }

    private func fail(_ id: Int, _ error: ControlError) {
        pending.removeValue(forKey: id)?.resume(throwing: error)
    }
}
