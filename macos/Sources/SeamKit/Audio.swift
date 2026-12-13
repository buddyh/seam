import Foundation

/// One machine's call state: whether an app is recording a real microphone.
public struct CallState: Sendable, Decodable, Equatable {
    public var active: Bool
    public var apps: [String]

    public init(active: Bool = false, apps: [String] = []) { self.active = active; self.apps = apps }

    enum CodingKeys: String, CodingKey { case active, apps }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        active = try c.decodeIfPresent(Bool.self, forKey: .active) ?? false
        apps = try c.decodeIfPresent([String].self, forKey: .apps) ?? []
    }

    /// App names fit for display: no control or bidi characters, no empty
    /// names, each cut to `maxNameLength`.
    public var displayApps: [String] { apps.compactMap(Self.displayName) }

    public static let maxNameLength = 40

    /// Strips control, format (bidi) and line-break characters, trims, and
    /// truncates with "..."; nil when nothing is left.
    public static func displayName(_ raw: String) -> String? {
        let bad: Set<Unicode.GeneralCategory> = [.control, .format, .lineSeparator, .paragraphSeparator]
        let kept = String(String.UnicodeScalarView(raw.unicodeScalars.filter { !bad.contains($0.properties.generalCategory) }))
        let name = kept.trimmingCharacters(in: .whitespaces)
        guard !name.isEmpty else { return nil }
        return name.count > maxNameLength ? String(name.prefix(maxNameLength - 3)) + "..." : name
    }

    /// "Google Chrome", "Zoom and Teams", or nil when no call.
    public var appList: String? {
        guard active else { return nil }
        let names = displayApps
        switch names.count {
        case 0: return "an app"
        case 1: return names[0]
        case 2: return "\(names[0]) and \(names[1])"
        default: return "\(names[0]), \(names[1]) and \(names.count - 2) more"
        }
    }
}

public enum AudioMode: String, Sendable, Equatable, CaseIterable {
    case manual, auto
}

/// The `audio` object of `status`, the `set_audio` reply and `audio` events.
/// A daemon that predates audio modes sends none; `Status.audio` is then nil.
public struct AudioState: Sendable, Decodable, Equatable {
    public var speakersMode: AudioMode
    public var micMode: AudioMode
    public var callGuard: Bool
    public var speakersRouted: Bool
    public var micRouted: Bool
    public var held: Bool
    public var localCall: CallState
    public var peerCall: CallState

    enum CodingKeys: String, CodingKey {
        case speakersMode = "speakers_mode", micMode = "mic_mode", callGuard = "call_guard"
        case speakersRouted = "speakers_routed", micRouted = "mic_routed", held, call
    }
    private enum CallKeys: String, CodingKey { case local, peer }

    public init(speakersMode: AudioMode = .manual, micMode: AudioMode = .auto, callGuard: Bool = true,
                speakersRouted: Bool = false, micRouted: Bool = false, held: Bool = false,
                localCall: CallState = CallState(), peerCall: CallState = CallState()) {
        self.speakersMode = speakersMode; self.micMode = micMode; self.callGuard = callGuard
        self.speakersRouted = speakersRouted; self.micRouted = micRouted; self.held = held
        self.localCall = localCall; self.peerCall = peerCall
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        func mode(_ key: CodingKeys, _ fallback: AudioMode) throws -> AudioMode {
            AudioMode(rawValue: try c.decodeIfPresent(String.self, forKey: key) ?? "") ?? fallback
        }
        speakersMode = try mode(.speakersMode, .manual)
        micMode = try mode(.micMode, .auto)
        callGuard = try c.decodeIfPresent(Bool.self, forKey: .callGuard) ?? true
        speakersRouted = try c.decodeIfPresent(Bool.self, forKey: .speakersRouted) ?? false
        micRouted = try c.decodeIfPresent(Bool.self, forKey: .micRouted) ?? false
        held = try c.decodeIfPresent(Bool.self, forKey: .held) ?? false
        if let call = try? c.nestedContainer(keyedBy: CallKeys.self, forKey: .call) {
            localCall = try call.decodeIfPresent(CallState.self, forKey: .local) ?? CallState()
            peerCall = try call.decodeIfPresent(CallState.self, forKey: .peer) ?? CallState()
        } else {
            localCall = CallState(); peerCall = CallState()
        }
    }

    /// "Held: call in Zoom on linux-box", or nil while not held. A call on both
    /// machines names both.
    public func heldNotice(localName: String, peerName: String) -> String? {
        guard held else { return nil }
        var parts: [String] = []
        if let apps = localCall.appList { parts.append("\(apps) on \(localName)") }
        if let apps = peerCall.appList { parts.append("\(apps) on \(peerName)") }
        guard !parts.isEmpty else { return "Held: call in progress" }
        return "Held: call in " + parts.joined(separator: ", ")
    }

    /// Request params for `set_audio`; only the given keys are sent.
    public static func setParams(speakers: AudioMode? = nil, mic: AudioMode? = nil,
                                 callGuard: Bool? = nil) -> [String: JSONValue] {
        var p: [String: JSONValue] = [:]
        if let speakers { p["speakers_mode"] = .string(speakers.rawValue) }
        if let mic { p["mic_mode"] = .string(mic.rawValue) }
        if let callGuard { p["call_guard"] = .bool(callGuard) }
        return p
    }
}

extension Status {
    /// Explain an idle route using only state the daemon has reported.
    /// A routed device can stay warm briefly without carrying audio.
    public func audioRoute(microphone: Bool) -> String {
        guard let audio else { return "Unavailable" }
        guard peers.contains(where: \.connected) else { return "No peer connected" }
        if microphone ? audio.micRouted : audio.speakersRouted {
            return microphone ? "Routed to peer" : "Routed to this Mac"
        }
        if features[microphone ? "mic" : "speakers"] == false { return "Sharing off" }
        let mode = microphone ? audio.micMode : audio.speakersMode
        if mode == .auto {
            if audio.held { return "Held off by Call Guard" }
            if !input { return "Input sharing off" }
            if !focus.isRemote { return "Waiting for remote input" }
        }
        return "Not routed"
    }
}
