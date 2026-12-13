import Foundation
import Observation

/// One `pair` event or `pair_start` reply (docs/CONTROL.md, "pair events").
/// Fields from earlier states stay on later ones, so each state is complete.
public struct PairState: Sendable, Decodable, Equatable {
    public var state: String
    public var mode: String?
    public var expiresIn: Int?
    public var pairPort: Int?
    public var code: String?
    public var peerName: String?
    public var fingerprint: String?
    public var savedAs: String?
    public var replaces: Bool
    public var error: String?

    /// The comparison code is exactly six ASCII digits, including leading zeros.
    public var hasValidCode: Bool {
        guard let code else { return false }
        return code.utf8.count == 6 && code.utf8.allSatisfy { (48...57).contains($0) }
    }

    enum CodingKeys: String, CodingKey {
        case state, mode, code, fingerprint, replaces, error
        case expiresIn = "expires_in"
        case pairPort = "pair_port"
        case peerName = "peer_name"
        case savedAs = "saved_as"
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        state = try c.decode(String.self, forKey: .state)
        mode = try c.decodeIfPresent(String.self, forKey: .mode)
        expiresIn = try c.decodeIfPresent(Int.self, forKey: .expiresIn)
        pairPort = try c.decodeIfPresent(Int.self, forKey: .pairPort)
        code = try c.decodeIfPresent(String.self, forKey: .code)
        peerName = try c.decodeIfPresent(String.self, forKey: .peerName)
        fingerprint = try c.decodeIfPresent(String.self, forKey: .fingerprint)
        savedAs = try c.decodeIfPresent(String.self, forKey: .savedAs)
        replaces = try c.decodeIfPresent(Bool.self, forKey: .replaces) ?? false
        error = try c.decodeIfPresent(String.self, forKey: .error)
    }

    public init(state: String, mode: String? = nil, expiresIn: Int? = nil, pairPort: Int? = nil,
                code: String? = nil, peerName: String? = nil, fingerprint: String? = nil,
                savedAs: String? = nil, replaces: Bool = false, error: String? = nil) {
        self.state = state; self.mode = mode; self.expiresIn = expiresIn; self.pairPort = pairPort
        self.code = code; self.peerName = peerName; self.fingerprint = fingerprint
        self.savedAs = savedAs; self.replaces = replaces; self.error = error
    }
}

public enum PairOutcome: Sendable, Equatable {
    case done(name: String, fingerprint: String)
    case failed(String)
    case cancelled(String)
    case timedOut
}

public enum PairPhase: Sendable, Equatable {
    case idle
    /// `pair_start` sent, no state back yet.
    case starting
    /// `waiting`, `code` or `confirmed`.
    case active(PairState)
    case finished(PairOutcome)

    public var isBusy: Bool {
        switch self {
        case .starting, .active: true
        default: false
        }
    }
}

/// The pairing state machine behind the "Pair a Machine" sheet. It is driven
/// only by control API events and replies.
///
/// The control connection that sends `pair_start` owns the pairing: the daemon
/// cancels it when that connection closes. The app has one connection, so any
/// disconnect ends a pairing this app started, and the controller says so.
/// A pairing started elsewhere (for example `seam pair`) is shown too, because
/// every subscribed connection gets the events; it is not ended by a reconnect.
@MainActor @Observable
public final class PairController {
    public private(set) var phase: PairPhase = .idle
    /// True when this app started the pairing.
    public private(set) var owned = false
    /// When the pairing window closes, from `expires_in` on the first state.
    public private(set) var deadline: Date?
    /// Whether the sheet should be on screen.
    public var sheetOpen = false
    /// The last command error, such as a refused `pair_confirm`.
    public private(set) var commandError: String?

    @ObservationIgnored private let client: ControlClient
    private var confirming = false
    @ObservationIgnored private var revision = 0

    public init(client: ControlClient) { self.client = client }

    public static let lostConnection = "Pairing cancelled: lost connection to the daemon."

    // MARK: events

    public func apply(_ event: ControlEvent) {
        switch event {
        case .pair(let st):
            // Even a terminal event received while idle supersedes a pending
            // snapshot of a session that has already ended.
            if !phase.isBusy { revision &+= 1 }
            apply(st)
        case .disconnected:
            revision &+= 1
            connectionLost()
        case .connected:
            revision &+= 1
            Task { [revision] in await syncFromDaemon(at: revision) }
        default: break
        }
    }

    private func apply(_ st: PairState) {
        switch st.state {
        case "waiting", "code", "confirmed":
            if !phase.isBusy {
                // `confirmed` only follows `code`; seen first it is a stale or
                // out-of-order state, not a pairing to show.
                if st.state == "confirmed" { return }
                // Started by another client: adopt it and show it.
                owned = false
                deadline = nil
                sheetOpen = true
                commandError = nil
            }
            if deadline == nil, let s = st.expiresIn { deadline = Date().addingTimeInterval(TimeInterval(s)) }
            phase = .active(st)
        case "done":
            guard phase.isBusy else { return }
            phase = .finished(.done(name: st.peerName ?? "the other machine", fingerprint: st.fingerprint ?? ""))
        case "failed":
            guard phase.isBusy else { return }
            phase = .finished(.failed(st.error ?? "Pairing failed."))
        case "cancelled":
            guard phase.isBusy else { return }
            phase = .finished(.cancelled("Pairing cancelled. Nothing was saved."))
        case "timeout":
            guard phase.isBusy else { return }
            phase = .finished(.timedOut)
        default:
            return  // unknown future state
        }
        revision &+= 1
    }

    /// Picks up a pairing that is already running (for example started by
    /// `seam pair`) when the app connects or reconnects.
    private func syncFromDaemon(at snapshot: Int) async {
        guard snapshot == revision, let data = try? await client.request("pair_status"),
              snapshot == revision,
              let st = try? data.decode(PairState.self) else { return }
        apply(st)
    }

    /// Quit: nothing to keep, the daemon is going away with its pairing.
    public func closeForQuit() {
        revision &+= 1
        phase = .idle
        sheetOpen = false
    }

    private func connectionLost() {
        guard phase.isBusy else { return }
        if owned {
            phase = .finished(.cancelled(Self.lostConnection))
        } else {
            phase = .idle
            sheetOpen = false
        }
    }

    // MARK: commands

    /// Starts a pairing. With `addr` this Mac dials; without it, it accepts.
    public func start(addr: String?, name: String?, edge: String) async {
        guard !phase.isBusy else { return }
        revision &+= 1
        let attempt = revision
        phase = .starting
        owned = true
        deadline = nil
        sheetOpen = true
        commandError = nil
        var params: [String: JSONValue] = [:]
        if let addr {
            params["addr"] = .string(addr)
            params["edge"] = .string(edge)
        }
        if let name, !name.isEmpty { params["name"] = .string(name) }
        do {
            let data = try await client.request("pair_start", params)
            // Events can overtake the reply; only the first state is taken from it.
            guard attempt == revision, case .starting = phase else { return }
            guard let st = try? data.decode(PairState.self), st.state == "waiting" else {
                throw ControlError.badReply
            }
            apply(st)
        } catch {
            guard attempt == revision, case .starting = phase else { return }
            phase = .finished(.failed(error.localizedDescription))
            if case ControlError.timedOut = error { _ = try? await client.request("pair_cancel") }
        }
    }

    /// The person's answer to the code on screen.
    public func confirm(accept: Bool) async {
        guard case .active(let st) = phase, st.state == "code", !confirming,
              !accept || st.hasValidCode else { return }
        let attempt = revision
        confirming = true
        defer { confirming = false }
        commandError = nil
        do {
            try await client.request("pair_confirm", ["accept": .bool(accept)])
        } catch {
            if attempt == revision { commandError = error.localizedDescription }
        }
    }

    /// Ends the pairing. The final state arrives as a `cancelled` event.
    public func cancel() async {
        guard phase.isBusy else { return }
        let attempt = revision
        do {
            let data = try await client.request("pair_cancel")
            if attempt == revision, data["was_active"] == .bool(false), phase.isBusy {
                phase = .finished(.cancelled("Pairing cancelled. Nothing was saved."))
            }
        } catch {
            // The daemon may still be pairing: stay busy so the next event is
            // matched to this app, and say that cancelling failed.
            if attempt == revision, phase.isBusy { commandError = "Could not cancel: \(error.localizedDescription)" }
        }
    }

    /// Closes the sheet and clears a finished pairing.
    public func dismiss() {
        guard !phase.isBusy else { return }
        phase = .idle
        sheetOpen = false
        commandError = nil
    }

    /// Back to the start form after a failed or cancelled pairing.
    public func reset() {
        guard !phase.isBusy else { return }
        phase = .idle
        commandError = nil
    }
}
