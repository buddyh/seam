import Foundation
import Testing
@testable import SeamKit

/// A controller wired to a fake daemon through the real client, with events
/// pumped the way AppModel does.
@MainActor
private final class Rig {
    let daemon = FakeDaemon()
    let client: ControlClient
    let controller: PairController
    var runner: Task<Void, Never>?
    var pump: Task<Void, Never>?
    var fd: Int32 = -1
    var statusReply = "null"

    init() {
        client = ControlClient(socketPath: daemon.path, requestTimeout: .seconds(3))
        controller = PairController(client: client)
    }

    func connect() async {
        runner = Task { [client] in await client.run() }
        pump = Task { [client, controller] in
            for await e in client.events { controller.apply(e) }
        }
        fd = await daemon.accept()
        await daemon.handshake(fd)
        // The controller asks for the current pairing on connect.
        let first = await request()
        if case .string("pair_status") = first["cmd"] ?? .null { reply(reqID(first), statusReply) }
        await wait { true }
    }

    func stop() {
        runner?.cancel(); pump?.cancel()
        daemon.closeAll()
    }

    func event(_ json: String) { daemon.send(fd, #"{"event":"pair","data":\#(json)}"# + "\n") }

    func reply(_ id: Int, _ data: String) { daemon.send(fd, #"{"id":\#(id),"ok":true,"data":\#(data)}"# + "\n") }

    func request() async -> JSONValue { await daemon.readObject(fd) }

    /// Polls up to 3 s for `cond`.
    func wait(_ cond: @MainActor () -> Bool) async {
        for _ in 0..<150 {
            if cond() { return }
            try? await Task.sleep(for: .milliseconds(20))
        }
    }
}

private func reqID(_ v: JSONValue) -> Int {
    if case .number(let n) = v["id"] { return Int(n) }
    return -1
}

private let codeEvent = #"{"state":"code","mode":"dial","expires_in":120,"code":"482913","peer_name":"linux-box","fingerprint":"cd34cd34cd34cd34cd34","saved_as":"linux-box-2","replaces":true}"#

@MainActor @Test func dialShowsCodeThenConfirmsAndFinishes() async throws {
    let r = Rig(); defer { r.stop() }
    await r.connect()
    let c = r.controller
    let starting = Task { await c.start(addr: "192.0.2.10", name: "linux-box", edge: "left") }

    let req = await r.request()
    #expect(req["cmd"] == .string("pair_start"))
    #expect(req["addr"] == .string("192.0.2.10"))
    #expect(req["edge"] == .string("left"))
    #expect(req["name"] == .string("linux-box"))
    r.reply(reqID(req), #"{"state":"waiting","mode":"dial","expires_in":120}"#)
    await starting.value
    #expect(c.owned && c.sheetOpen)
    guard case .active(let w) = c.phase else { Issue.record("expected active, got \(c.phase)"); return }
    #expect(w.state == "waiting")
    #expect(c.deadline != nil)

    r.event(codeEvent)
    await r.wait { if case .active(let s) = c.phase { s.state == "code" } else { false } }
    guard case .active(let s) = c.phase else { Issue.record("expected code, got \(c.phase)"); return }
    #expect(s.code == "482913")
    #expect(s.savedAs == "linux-box-2")
    #expect(s.replaces)

    let confirming = Task { await c.confirm(accept: true) }
    let conf = await r.request()
    #expect(conf["cmd"] == .string("pair_confirm"))
    #expect(conf["accept"] == .bool(true))
    r.reply(reqID(conf), #"{"state":"confirmed"}"#)
    await confirming.value
    r.event(#"{"state":"confirmed","code":"482913","peer_name":"linux-box","fingerprint":"cd34","saved_as":"linux-box-2","replaces":true}"#)
    r.event(#"{"state":"done","peer_name":"linux-box-2","fingerprint":"cd34"}"#)
    await r.wait { if case .finished = c.phase { true } else { false } }
    #expect(c.phase == .finished(.done(name: "linux-box-2", fingerprint: "cd34")))

    c.dismiss()
    #expect(c.phase == .idle && !c.sheetOpen)
}

@MainActor @Test func acceptModeSendsNoAddressAndKeepsTheWindowDeadline() async throws {
    let r = Rig(); defer { r.stop() }
    await r.connect()
    let c = r.controller
    let starting = Task { await c.start(addr: nil, name: nil, edge: "right") }
    let req = await r.request()
    #expect(req["addr"] == nil && req["edge"] == nil && req["name"] == nil)
    r.reply(reqID(req), #"{"state":"waiting","mode":"accept","expires_in":120,"pair_port":7462}"#)
    await starting.value
    guard case .active(let s) = c.phase else { Issue.record("expected active"); return }
    #expect(s.mode == "accept" && s.pairPort == 7462)
    let first = c.deadline
    r.event(codeEvent)
    await r.wait { if case .active(let s) = c.phase { s.state == "code" } else { false } }
    #expect(c.deadline == first)  // the code state does not restart the countdown
}

@MainActor @Test func declineEndsAsCancelled() async throws {
    let r = Rig(); defer { r.stop() }
    await r.connect()
    let c = r.controller
    let starting = Task { await c.start(addr: "linux-box", name: nil, edge: "right") }
    let req = await r.request()
    r.reply(reqID(req), #"{"state":"waiting"}"#)
    await starting.value
    r.event(codeEvent)
    await r.wait { if case .active(let s) = c.phase { s.state == "code" } else { false } }

    let declining = Task { await c.confirm(accept: false) }
    let conf = await r.request()
    #expect(conf["accept"] == .bool(false))
    r.reply(reqID(conf), #"{}"#)
    await declining.value
    r.event(#"{"state":"cancelled","code":"482913"}"#)
    await r.wait { if case .finished = c.phase { true } else { false } }
    #expect(c.phase == .finished(.cancelled("Pairing cancelled. Nothing was saved.")))
}

@MainActor @Test func timeoutAndFailureAreFinal() async throws {
    let r = Rig(); defer { r.stop() }
    await r.connect()
    let c = r.controller
    r.event(#"{"state":"waiting","mode":"accept","expires_in":120}"#)  // started elsewhere
    await r.wait { c.phase.isBusy }
    r.event(#"{"state":"timeout","error":"the pairing window closed"}"#)
    await r.wait { !c.phase.isBusy }
    #expect(c.phase == .finished(.timedOut))
    // A stale final state after it must not change anything.
    r.event(#"{"state":"failed","error":"late"}"#)
    r.event(#"{"state":"waiting","mode":"accept","expires_in":120}"#)
    await r.wait { c.phase.isBusy }
    r.event(#"{"state":"failed","error":"possible tampering"}"#)
    await r.wait { !c.phase.isBusy }
    #expect(c.phase == .finished(.failed("possible tampering")))
}

@MainActor @Test func startRefusedShowsTheDaemonError() async throws {
    let r = Rig(); defer { r.stop() }
    await r.connect()
    let c = r.controller
    let starting = Task { await c.start(addr: "linux-box", name: nil, edge: "right") }
    let req = await r.request()
    r.daemon.send(r.fd, #"{"id":\#(reqID(req)),"ok":false,"error":"a pairing is already running"}"# + "\n")
    await starting.value
    #expect(c.phase == .finished(.failed("a pairing is already running")))
    c.reset()
    #expect(c.phase == .idle && c.sheetOpen)
}

@MainActor @Test func eventsThatOvertakeTheStartReplyWin() async throws {
    let r = Rig(); defer { r.stop() }
    await r.connect()
    let c = r.controller
    let starting = Task { await c.start(addr: "linux-box", name: nil, edge: "right") }
    let req = await r.request()
    r.event(codeEvent)
    await r.wait { if case .active = c.phase { true } else { false } }
    r.reply(reqID(req), #"{"state":"waiting","mode":"dial","expires_in":120}"#)  // late, older
    await starting.value
    guard case .active(let s) = c.phase else { Issue.record("expected active"); return }
    #expect(s.state == "code")
}

@MainActor @Test func lostConnectionCancelsAnOwnedPairing() async throws {
    let r = Rig(); defer { r.stop() }
    await r.connect()
    let c = r.controller
    let starting = Task { await c.start(addr: "linux-box", name: nil, edge: "right") }
    let req = await r.request()
    r.reply(reqID(req), #"{"state":"waiting"}"#)
    await starting.value
    r.event(codeEvent)
    await r.wait { if case .active(let s) = c.phase { s.state == "code" } else { false } }

    shutdown(r.fd, SHUT_RDWR)  // the daemon goes away
    await r.wait { !c.phase.isBusy }
    #expect(c.phase == .finished(.cancelled(PairController.lostConnection)))
    #expect(c.sheetOpen)  // stays up so the message is seen
}

@MainActor @Test func lostConnectionWhileStartingFails() async throws {
    let r = Rig(); defer { r.stop() }
    await r.connect()
    let c = r.controller
    let starting = Task { await c.start(addr: "linux-box", name: nil, edge: "right") }
    _ = await r.request()
    shutdown(r.fd, SHUT_RDWR)
    await starting.value
    await r.wait { !c.phase.isBusy }
    #expect(c.phase == .finished(.cancelled(PairController.lostConnection))
            || c.phase == .finished(.failed(ControlError.notConnected.localizedDescription)))
}

@MainActor @Test func pairingStartedElsewhereIsShownAndSurvivesNoReconnectMessage() async throws {
    let r = Rig(); defer { r.stop() }
    await r.connect()
    let c = r.controller
    r.event(codeEvent)
    await r.wait { c.phase.isBusy }
    #expect(!c.owned && c.sheetOpen)
    shutdown(r.fd, SHUT_RDWR)
    await r.wait { !c.phase.isBusy }
    #expect(c.phase == .idle && !c.sheetOpen)
}

@MainActor @Test func cancelAsksTheDaemonAndTheEventFinishesIt() async throws {
    let r = Rig(); defer { r.stop() }
    await r.connect()
    let c = r.controller
    r.event(#"{"state":"waiting","mode":"accept","expires_in":120}"#)
    await r.wait { c.phase.isBusy }
    let cancelling = Task { await c.cancel() }
    let req = await r.request()
    #expect(req["cmd"] == .string("pair_cancel"))
    r.reply(reqID(req), #"{"was_active":true}"#)
    r.event(#"{"state":"cancelled"}"#)
    await cancelling.value
    await r.wait { !c.phase.isBusy }
    #expect(c.phase == .finished(.cancelled("Pairing cancelled. Nothing was saved.")))
}

@MainActor @Test func cancelErrorStaysBusyAndKeepsOwnership() async throws {
    let r = Rig(); defer { r.stop() }
    await r.connect()
    let c = r.controller
    let starting = Task { await c.start(addr: "linux-box", name: nil, edge: "right") }
    let req = await r.request()
    r.reply(reqID(req), #"{"state":"waiting"}"#)
    await starting.value
    let cancelling = Task { await c.cancel() }
    let cancel = await r.request()
    r.daemon.send(r.fd, #"{"id":\#(reqID(cancel)),"ok":false,"error":"internal error"}"# + "\n")
    await cancelling.value
    #expect(c.phase.isBusy && c.owned)
    #expect(c.commandError?.contains("internal error") == true)
    r.event(codeEvent)  // the daemon pairing is still live
    await r.wait { if case .active(let s) = c.phase { s.state == "code" } else { false } }
    #expect(c.owned)
}

@MainActor @Test func strayConfirmedIsIgnoredWhenIdle() async throws {
    let r = Rig(); defer { r.stop() }
    await r.connect()
    let c = r.controller
    r.event(#"{"state":"confirmed","code":"111111"}"#)
    r.event(#"{"state":"waiting","mode":"accept","expires_in":120}"#)
    await r.wait { c.phase.isBusy }
    guard case .active(let s) = c.phase else { Issue.record("expected active"); return }
    #expect(s.state == "waiting")  // the stray confirmed did not open anything first
}

@MainActor @Test func doubleConfirmSendsOneRequest() async throws {
    let r = Rig(); defer { r.stop() }
    await r.connect()
    let c = r.controller
    r.event(codeEvent)
    await r.wait { c.phase.isBusy }
    let a = Task { await c.confirm(accept: true) }
    let b = Task { await c.confirm(accept: true) }
    let conf = await r.request()
    #expect(conf["cmd"] == .string("pair_confirm"))
    try await Task.sleep(for: .milliseconds(150))
    r.reply(reqID(conf), "{}")
    await a.value; await b.value
    // No second pair_confirm may be waiting: the next request is the cancel.
    let cancelling = Task { await c.cancel() }
    let next = await r.request()
    #expect(next["cmd"] == .string("pair_cancel"))
    r.reply(reqID(next), #"{"was_active":true}"#)
    await cancelling.value
}

@MainActor @Test func pairingRunningElsewhereShowsOnConnect() async throws {
    let r = Rig(); defer { r.stop() }
    r.statusReply = codeEvent
    await r.connect()
    let c = r.controller
    await r.wait { c.phase.isBusy }
    guard case .active(let s) = c.phase else { Issue.record("expected active"); return }
    #expect(s.code == "482913" && !c.owned && c.sheetOpen)
}

@MainActor @Test func malformedStartAllowsRetry() async {
    let r = Rig(); defer { r.stop() }
    await r.connect()
    let c = r.controller
    for data in ["{}", #"{"state":"unexpected"}"#] {
        let start = Task { await c.start(addr: nil, name: nil, edge: "right") }
        let req = await r.request()
        r.reply(reqID(req), data)
        await start.value
        #expect(c.phase == .finished(.failed(ControlError.badReply.localizedDescription)))
        guard !c.phase.isBusy else { return }
        c.reset()
    }
}

@MainActor @Test func stalePairStatusCannotFinishANewAttempt() async {
    let r = Rig(); defer { r.stop() }
    await r.connect()
    let c = r.controller
    c.apply(.connected(nil, Status(name: "Mac")))
    let snapshot = await r.request()
    #expect(snapshot["cmd"] == .string("pair_status"))
    c.apply(.pair(PairState(state: "waiting")))
    r.reply(reqID(snapshot), #"{"state":"done","peer_name":"Old"}"#)
    try? await Task.sleep(for: .milliseconds(100))
    #expect(c.phase == .active(PairState(state: "waiting")))
}

@Test func comparisonCodeMustBeSixASCIIDigits() {
    #expect(PairState(state: "code", code: "000123").hasValidCode)
    for code in [nil, "", "12345", "1234567", "12 345", "１２３４５６", "------"] {
        #expect(!PairState(state: "code", code: code).hasValidCode)
    }
}

@MainActor @Test func missingCodeCannotBeAcceptedButCanBeDeclined() async {
    let r = Rig(); defer { r.stop() }
    await r.connect()
    let c = r.controller
    c.apply(.pair(PairState(state: "code")))
    await c.confirm(accept: true)
    let decline = Task { await c.confirm(accept: false) }
    let request = await r.request()
    #expect(request["accept"] == .bool(false))
    r.reply(reqID(request), "{}")
    await decline.value
}

@MainActor @Test func lateSnapshotCannotReopenAnEndedSession() async {
    let r = Rig(); defer { r.stop() }
    await r.connect()
    let c = r.controller
    c.apply(.connected(nil, Status(name: "Mac")))
    let snapshot = await r.request()
    c.apply(.pair(PairState(state: "cancelled")))
    r.reply(reqID(snapshot), codeEvent)
    try? await Task.sleep(for: .milliseconds(100))
    #expect(c.phase == .idle && !c.sheetOpen)
}
