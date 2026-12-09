import Testing
@testable import SeamKit

@MainActor
private final class FakeNotifier: SecureInputNotifier {
    var posted: [(title: String, body: String)] = []
    func notify(title: String, body: String) { posted.append((title, body)) }
}

@MainActor
private func status(remote: Bool = false, active: Bool = false, app: String? = nil, blocked: Bool = false) -> Status {
    Status(name: "mac", focus: Focus(isRemote: remote, peer: remote ? "linux-box" : nil),
           secureInput: SecureInput(active: active, app: app, blocked: blocked))
}

@MainActor @Test func startingWhileRemoteNotifiesOncePerEpisode() {
    let n = FakeNotifier()
    let a = SecureInputAlerts(notifier: n)
    a.update(status(remote: true))
    a.update(status(remote: false, active: true, app: "Terminal"))
    #expect(n.posted.count == 1)
    #expect(n.posted[0].body.contains("Terminal"))
    // Status keeps arriving, and edge hits are refused: still one.
    a.update(status(active: true, app: "Terminal"))
    a.update(status(active: true, app: "Terminal", blocked: true))
    #expect(n.posted.count == 1)
    // It ends; a new episode may notify again.
    a.update(status())
    a.update(status(remote: true))
    a.update(status(active: true, app: "Terminal"))
    #expect(n.posted.count == 2)
}

@MainActor @Test func startingWhileLocalStaysQuietUntilAnEdgeHitIsRefused() {
    let n = FakeNotifier()
    let a = SecureInputAlerts(notifier: n)
    a.update(status())
    a.update(status(active: true, app: "1Password"))
    #expect(n.posted.isEmpty)
    a.update(status(active: true, app: "1Password", blocked: true))
    #expect(n.posted.count == 1)
    a.update(status(active: true, app: "1Password", blocked: true))
    #expect(n.posted.count == 1)
}

@MainActor @Test func aNewHolderGetsItsOwnNotification() {
    let n = FakeNotifier()
    let a = SecureInputAlerts(notifier: n)
    a.update(status(active: true, app: "Terminal", blocked: true))
    a.update(status(active: true, app: "1Password", blocked: true))
    #expect(n.posted.count == 2)
    #expect(n.posted[1].body.contains("1Password"))
}

@MainActor @Test func resetEndsTheEpisode() {
    let n = FakeNotifier()
    let a = SecureInputAlerts(notifier: n)
    a.update(status(active: true, blocked: true))
    a.reset()
    a.update(status(active: true, blocked: true))
    #expect(n.posted.count == 2)
}

@MainActor @Test func theLockScreenIsNotAnnounced() {
    let n = FakeNotifier()
    let a = SecureInputAlerts(notifier: n)
    a.update(status(remote: true))
    a.update(status(active: true, app: "loginwindow", blocked: true))
    #expect(n.posted.isEmpty)
}
