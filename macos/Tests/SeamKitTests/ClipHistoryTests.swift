import Foundation
import Testing
@testable import SeamKit

private let sample = #"""
{"limit":50,"future":true,"items":[
 {"id":7,"kind":"png","source":"linux-box","local":false,"time":1700000060000,"bytes":4096,"width":1920,"height":1080},
 {"id":6,"kind":"text","source":"mac","local":true,"time":1700000000000,"bytes":11,"preview":"hello world","extra":[1]},
 {"kind":"text"},
 {"id":5,"kind":"text","source":"linux-box","local":false,"time":1699999000000,"bytes":20,"preview":"Café menu"}
]}
"""#.replacingOccurrences(of: "\n", with: "")  // one JSON line

private func decode(_ json: String) throws -> ClipHistory {
    try JSONDecoder().decode(JSONValue.self, from: Data(json.utf8)).decode(ClipHistory.self)
}

@Test func decodesTheListAndSkipsABrokenItem() throws {
    let h = try decode(sample)
    #expect(h.limit == 50)
    #expect(h.items.map(\.id) == [7, 6, 5])  // the item without an id is skipped
    let png = h.items[0]
    #expect(png.isImage && png.symbol == "photo")
    #expect(png.title == "Image 1920 x 1080")
    #expect(!png.local && png.source == "linux-box")
    #expect(png.time == Date(timeIntervalSince1970: 1_700_000_060))
    let text = h.items[1]
    #expect(!text.isImage && text.symbol == "doc.plaintext")
    #expect(text.title == "hello world" && text.local && text.bytes == 11)
    #expect(text.detail(now: Date(timeIntervalSince1970: 1_700_000_300)) == "mac, 5 min ago")
}

@Test func searchMatchesEveryWordIgnoringCaseAndAccents() throws {
    let h = try decode(sample)
    #expect(h.matching("").count == 3)
    #expect(h.matching("  ").count == 3)
    #expect(h.matching("HELLO").map(\.id) == [6])
    #expect(h.matching("cafe").map(\.id) == [5])
    #expect(h.matching("linux-box").map(\.id) == [7, 5])
    #expect(h.matching("image").map(\.id) == [7])
    #expect(h.matching("menu linux").map(\.id) == [5])
    #expect(h.matching("menu mac").isEmpty)
}

@Test func agesReadNaturally() {
    let now = Date(timeIntervalSince1970: 1_000_000)
    func age(_ s: Double) -> String { ClipFormat.age(of: now.addingTimeInterval(-s), now: now) }
    #expect(age(2) == "just now")
    #expect(age(-30) == "just now")  // clock skew between machines
    #expect(age(45) == "45 s ago")
    #expect(age(5 * 60 + 10) == "5 min ago")
    #expect(age(3 * 3600) == "3 h ago")
    #expect(age(2 * 86400 + 5) == "2 d ago")
}

/// A store wired to a fake daemon through the real client, with events
/// pumped the way AppModel does.
@MainActor
private final class Rig {
    let daemon = FakeDaemon()
    let client: ControlClient
    let store: ClipHistoryStore
    var runner: Task<Void, Never>?
    var pump: Task<Void, Never>?
    var fd: Int32 = -1

    init() {
        client = ControlClient(socketPath: daemon.path, requestTimeout: .seconds(3))
        store = ClipHistoryStore(client: client)
    }

    func connect() async {
        runner = Task { [client] in await client.run() }
        pump = Task { [client, store] in
            for await e in client.events { store.apply(e) }
        }
        fd = await daemon.accept()
        await daemon.handshake(fd)
    }

    func stop() {
        runner?.cancel(); pump?.cancel()
        daemon.closeAll()
    }

    func request() async -> JSONValue { await daemon.readObject(fd) }

    func reply(_ req: JSONValue, _ data: String) {
        daemon.send(fd, #"{"id":\#(id(req)),"ok":true,"data":\#(data)}"# + "\n")
    }

    func fail(_ req: JSONValue, _ error: String) {
        daemon.send(fd, #"{"id":\#(id(req)),"ok":false,"error":"\#(error)"}"# + "\n")
    }

    func event(_ data: String) { daemon.send(fd, #"{"event":"clip_history","data":\#(data)}"# + "\n") }

    private func id(_ v: JSONValue) -> Int {
        if case .number(let n) = v["id"] { return Int(n) }
        return -1
    }

    /// Polls up to 3 s for `cond`.
    func wait(_ cond: @MainActor () -> Bool) async -> Bool {
        for _ in 0..<150 {
            if cond() { return true }
            try? await Task.sleep(for: .milliseconds(20))
        }
        return cond()
    }
}

@MainActor @Test func storeLoadsOnConnectFollowsEventsCopiesAndClears() async throws {
    let r = Rig(); defer { r.stop() }
    await r.connect()
    let s = r.store
    #expect(s.isOff && s.items.isEmpty)

    // The store asks for the list as soon as the connection is up.
    let list = await r.request()
    #expect(list["cmd"] == .string("clip_history"))
    r.reply(list, sample)
    #expect(await r.wait { s.items.count == 3 })
    #expect(!s.isOff)

    // A pushed event replaces the list.
    r.event(#"{"limit":50,"items":[{"id":8,"kind":"text","source":"mac","local":true,"time":1700000100000,"bytes":3,"preview":"new"}]}"#)
    #expect(await r.wait { s.items.map(\.id) == [8] })

    // Copy sends the item id and reports success.
    let item = s.items[0]
    let copying = Task { await s.copy(item) }
    let copy = await r.request()
    #expect(copy["cmd"] == .string("clip_copy"))
    #expect(copy["item"] == .number(8))
    r.reply(copy, "{}")
    #expect(await copying.value)
    #expect(s.lastError == nil)

    // A refused copy is reported.
    let again = Task { await s.copy(item) }
    let refused = await r.request()
    r.fail(refused, "no clipboard history item 8")
    #expect(await again.value == false)
    #expect(s.lastError == "no clipboard history item 8")

    // Clear empties the list at once.
    let clearing = Task { await s.clear() }
    let clear = await r.request()
    #expect(clear["cmd"] == .string("clip_clear"))
    r.reply(clear, #"{"cleared":1}"#)
    await clearing.value
    #expect(s.items.isEmpty && !s.isOff)

    // Losing the daemon empties the store.
    r.event(sample)
    #expect(await r.wait { s.items.count == 3 })
    shutdown(r.fd, SHUT_RDWR)
    #expect(await r.wait { s.items.isEmpty })
}

@Test func clientDecodesClipHistoryEvents() async throws {
    let d = FakeDaemon()
    defer { d.closeAll() }
    let client = ControlClient(socketPath: d.path)
    let runner = Task { await client.run() }
    defer { runner.cancel() }
    var it = client.events.makeAsyncIterator()
    let fd = await d.accept()
    await d.handshake(fd)
    _ = await it.next()
    d.send(fd, #"{"event":"clip_history","data":\#(sample)}"# + "\n")
    guard case .clipHistory(let h) = await it.next() else { Issue.record("expected a clip_history event"); return }
    #expect(h.items.count == 3)
}

@MainActor @Test func storeSuppressesStaleRefreshAndTracksPresentationToken() async {
    let r = Rig(); defer { r.stop() }
    await r.connect()
    let s = r.store

    // Presentation token advances on begin/end and clears stale error.
    s.lastError = "old error"
    let t1 = s.beginPresentation()
    #expect(s.isCurrentPresentation(t1))
    #expect(s.lastError == nil)
    s.endPresentation()
    #expect(!s.isCurrentPresentation(t1))
    let t2 = s.beginPresentation()
    #expect(t2 > t1 && s.isCurrentPresentation(t2))

    // Initial connect triggers a refresh request; hold its reply while a newer event arrives.
    let staleReq = await r.request()
    #expect(staleReq["cmd"] == .string("clip_history"))
    r.event(#"{"limit":50,"items":[{"id":99,"kind":"text","source":"mac","local":true,"time":1700000200000,"bytes":5,"preview":"fresh"}]}"#)
    #expect(await r.wait { s.items.map(\.id) == [99] })

    // Now deliver the stale refresh reply; it must NOT overwrite the newer event state.
    r.reply(staleReq, sample)
    try? await Task.sleep(for: .milliseconds(50))
    #expect(s.items.map(\.id) == [99])
}
