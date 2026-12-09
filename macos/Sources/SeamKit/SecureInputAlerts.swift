import Foundation

/// Posts a user notification. The real one lives in the app target, which
/// has a bundle; tests use a fake.
@MainActor
public protocol SecureInputNotifier {
    func notify(title: String, body: String)
}

/// Decides when secure input deserves a notification. The menu line is
/// easy to miss, so a notification goes out once per holder per episode:
/// when secure input starts while focus was on the peer, or on the first
/// edge hit it refuses. An episode ends when secure input does.
@MainActor
public final class SecureInputAlerts {
    private let notifier: SecureInputNotifier
    private var active = false
    private var wasRemote = false
    /// The holder already announced in this episode. "" stands for an unnamed one.
    private var announced: String?

    public init(notifier: SecureInputNotifier) { self.notifier = notifier }

    /// Forget everything, for example when the daemon goes away.
    public func reset() { active = false; wasRemote = false; announced = nil }

    public func update(_ status: Status) {
        let si = status.secureInput
        defer { wasRemote = status.focus.isRemote }
        guard si.active else { active = false; announced = nil; return }
        // The lock screen holds secure input; locking already returns focus.
        guard si.app != "loginwindow" else { active = true; return }
        let holder = si.app ?? ""
        let started = !active
        active = true
        guard announced != holder else { return }
        let who = si.app ?? "An app"
        if started && wasRemote {
            announced = holder
            notifier.notify(title: "Keyboard returned to this Mac",
                            body: "\(who) is using secure input, so keys cannot be shared until it stops.")
        } else if si.blocked {
            announced = holder
            notifier.notify(title: "Cannot switch to the other machine",
                            body: "\(who) is using secure input. Sharing resumes when it stops.")
        }
    }
}
