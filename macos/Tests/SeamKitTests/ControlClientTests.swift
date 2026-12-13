import Foundation
import Testing
@testable import SeamKit

/// Collects events from the client's ordered stream.
private func next(_ it: inout AsyncStream<ControlEvent>.Iterator) async -> ControlEvent? {
    await it.next()
}

private func statusName(_ e: ControlEvent?) -> String {
    switch e {
    case .connected(_, let s): "connected:\(s.name)"
    case .status(let s): "status:\(s.name)"
    case .pair(let p): "pair:\(p.state)"
    case .clipHistory(let h): "clips:\(h.items.count)"
    case .audio(let a): "audio:\(a.speakersMode.rawValue)"
    case .disconnected: "disconnected"
    case nil: "end"
    }
}

@Test func handshakeSplitReadsAndCoalescedLines() async throws {
    let d = FakeDaemon()
    defer { d.closeAll() }
    let client = ControlClient(socketPath: d.path)
    let runner = Task { await client.run() }
    defer { runner.cancel() }
    var it = client.events.makeAsyncIterator()

    let fd = await d.accept()
    // hello reply split mid-line; subscribe reply and a pushed event in one write.
    let h = try #require(await d.readRequest(fd))
    let s = try #require(await d.readRequest(fd))
    d.send(fd, #"{"id":\#(h.id),"ok":true,"da"#)
    try await Task.sleep(for: .milliseconds(50))
    d.send(fd, #"ta":{"api":1,"version":"9.9","future":true}}"# + "\n")
    let ev = FakeDaemon.status.replacingOccurrences(of: "\"mac\"", with: "\"mac2\"")
    d.send(fd, #"{"id":\#(s.id),"ok":true,"data":\#(FakeDaemon.status)}"# + "\n"
        + #"{"event":"unknown_thing","data":{}}"# + "\n"
        + #"{"event":"status","data":\#(ev)}"# + "\n")

    let first = await next(&it)
    guard case .connected(let hello, _) = first else { Issue.record("expected connected"); return }
    #expect(hello?.version == "9.9")
    #expect(statusName(await next(&it)) == "status:mac2")  // unknown event skipped
}

@Test func repliesInterleavedWithEventsMatchById() async throws {
    let d = FakeDaemon()
    defer { d.closeAll() }
    let client = ControlClient(socketPath: d.path)
    let runner = Task { await client.run() }
    defer { runner.cancel() }
    var it = client.events.makeAsyncIterator()
    let fd = await d.accept()
    await d.handshake(fd)
    _ = await next(&it)

    async let reply: JSONValue = client.request("set_feature", ["feature": .string("mic")])
    let r = try #require(await d.readRequest(fd))
    func ev(_ n: String) -> String {
        let body = FakeDaemon.status.replacingOccurrences(of: "\"mac\"", with: "\"" + n + "\"")
        return #"{"event":"status","data":"# + body + "}\n"
    }
    d.send(fd, ev("e1"))
    d.send(fd, #"{"id":9999,"ok":true,"data":{"stray":true}}"# + "\n")  // id mismatch: dropped
    d.send(fd, #"{"id":\#(r.id),"ok":true,"data":{"clipboard":true}}"# + "\n")
    d.send(fd, ev("e2"))

    let value = try await reply
    #expect(value["clipboard"] == .bool(true))
    #expect(statusName(await next(&it)) == "status:e1")
    #expect(statusName(await next(&it)) == "status:e2")
}

@Test func errorReplyThrowsDaemonError() async throws {
    let d = FakeDaemon()
    defer { d.closeAll() }
    let client = ControlClient(socketPath: d.path)
    let runner = Task { await client.run() }
    defer { runner.cancel() }
    var it = client.events.makeAsyncIterator()
    let fd = await d.accept()
    await d.handshake(fd)
    _ = await next(&it)

    async let reply: JSONValue = client.request("set_feature")
    let r = try #require(await d.readRequest(fd))
    d.send(fd, #"{"id":\#(r.id),"ok":false,"error":"unknown feature"}"# + "\n")
    do { _ = try await reply; Issue.record("expected error") }
    catch ControlError.daemon(let m) { #expect(m == "unknown feature") }
}

@Test func unansweredRequestTimesOut() async throws {
    let d = FakeDaemon()
    defer { d.closeAll() }
    let client = ControlClient(socketPath: d.path, requestTimeout: .milliseconds(300))
    let runner = Task { await client.run() }
    defer { runner.cancel() }
    var it = client.events.makeAsyncIterator()
    let fd = await d.accept()
    await d.handshake(fd)
    _ = await next(&it)

    do { _ = try await client.request("status"); Issue.record("expected timeout") }
    catch ControlError.timedOut {}
    _ = fd
}

@Test func downThenReconnectEmitsOrderedEvents() async throws {
    let d = FakeDaemon()
    defer { d.closeAll() }
    let client = ControlClient(socketPath: d.path)
    let runner = Task { await client.run() }
    defer { runner.cancel() }
    var it = client.events.makeAsyncIterator()

    let fd = await d.accept()
    await d.handshake(fd)
    #expect(statusName(await next(&it)) == "connected:mac")
    shutdown(fd, SHUT_RDWR)
    #expect(statusName(await next(&it)) == "disconnected")
    _ = await d.accept()  // the client reconnects within about a second
    // (no handshake reply needed to see the client dial again)
}

@Test func noDaemonEmitsDisconnectedOnce() async throws {
    let client = ControlClient(socketPath: "/tmp/seamt-nonexistent.sock")
    let runner = Task { await client.run() }
    defer { runner.cancel() }
    var it = client.events.makeAsyncIterator()
    #expect(statusName(await next(&it)) == "disconnected")
}

@Test func setAudioRequestAndAudioEvent() async throws {
    let d = FakeDaemon()
    defer { d.closeAll() }
    let client = ControlClient(socketPath: d.path)
    let runner = Task { await client.run() }
    defer { runner.cancel() }
    var it = client.events.makeAsyncIterator()
    let fd = await d.accept()
    await d.handshake(fd)
    _ = await next(&it)

    async let reply: JSONValue = client.request("set_audio", AudioState.setParams(speakers: .auto, callGuard: false))
    let obj = await d.readObject(fd)
    #expect(obj["cmd"] == .string("set_audio"))
    #expect(obj["speakers_mode"] == .string("auto"))
    #expect(obj["call_guard"] == .bool(false))
    #expect(obj["mic_mode"] == nil)
    let audio = #"{"speakers_mode":"auto","mic_mode":"auto","call_guard":false,"held":false,"call":{"local":{"active":false,"apps":[]},"peer":{"active":false,"apps":[]}}}"#
    d.send(fd, #"{"id":\#(obj["id"].map { v -> Int in if case .number(let n) = v { Int(n) } else { 0 } } ?? 0),"ok":true,"data":\#(audio)}"# + "\n")
    d.send(fd, #"{"event":"audio","data":\#(audio)}"# + "\n")

    let state = try await reply.decode(AudioState.self)
    #expect(state.speakersMode == .auto && !state.callGuard)
    guard case .audio(let ev) = await next(&it) else { Issue.record("expected an audio event"); return }
    #expect(ev.speakersMode == .auto)
}

@Test(arguments: ["rejected", "malformed", "silent"])
func failedSubscriptionReconnects(_ failure: String) async throws {
    let d = FakeDaemon()
    defer { d.closeAll() }
    let client = ControlClient(socketPath: d.path, requestTimeout: .milliseconds(500))
    let runner = Task { await client.run() }
    defer { runner.cancel() }
    // Bound the wait for events even if a regression leaves the socket open.
    let deadline = Task {
        try await Task.sleep(for: .seconds(5))
        runner.cancel()
    }
    defer { deadline.cancel() }
    var it = client.events.makeAsyncIterator()
    let fd = await d.accept()
    _ = await d.readRequest(fd)
    let sub = try #require(await d.readRequest(fd))
    if failure == "rejected" {
        d.send(fd, #"{"id":\#(sub.id),"ok":false,"error":"busy"}"# + "\n")
    } else if failure == "malformed" {
        d.send(fd, #"{"id":\#(sub.id),"ok":true,"data":[]}"# + "\n")
    } else {
        do { try await client.request("status"); Issue.record("command sent before subscription") }
        catch ControlError.notConnected {}
        catch { Issue.record("expected an immediate notConnected error, got \(error)") }
    }
    try #require(statusName(await next(&it)) == "disconnected")
    let retry = await d.accept(timeoutMS: 3000)
    try #require(retry >= 0)
    await d.handshake(retry)
    #expect(statusName(await next(&it)) == "connected:mac")
}
