import Foundation

/// Minimal JSON value, used for requests and for tolerant decoding of `data`.
public enum JSONValue: Sendable, Codable, Equatable {
    case null
    case bool(Bool)
    case number(Double)
    case string(String)
    case array([JSONValue])
    case object([String: JSONValue])

    public init(from decoder: Decoder) throws {
        let c = try decoder.singleValueContainer()
        if c.decodeNil() { self = .null }
        else if let v = try? c.decode(Bool.self) { self = .bool(v) }
        else if let v = try? c.decode(Double.self) { self = .number(v) }
        else if let v = try? c.decode(String.self) { self = .string(v) }
        else if let v = try? c.decode([JSONValue].self) { self = .array(v) }
        else { self = .object(try c.decode([String: JSONValue].self)) }
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.singleValueContainer()
        switch self {
        case .null: try c.encodeNil()
        case .bool(let v): try c.encode(v)
        case .number(let v): try c.encode(v)
        case .string(let v): try c.encode(v)
        case .array(let v): try c.encode(v)
        case .object(let v): try c.encode(v)
        }
    }

    public func decode<T: Decodable>(_ type: T.Type) throws -> T {
        try JSONDecoder().decode(T.self, from: JSONEncoder().encode(self))
    }

    public subscript(key: String) -> JSONValue? {
        if case .object(let o) = self { return o[key] }
        return nil
    }
}

public struct PeerInfo: Sendable, Decodable, Equatable, Identifiable {
    public var name: String
    public var fingerprint: String
    public var addr: String?
    public var edge: String?
    public var connected: Bool
    public var allowControl = false
    public var acceptsInput: Bool?
    public var audioPeer: Bool?
    public var remoteAddr: String?
    public var latencyMs: Int?
    public var monitors: [MonitorInfo]
    public var id: String { name }

    enum CodingKeys: String, CodingKey {
        case name, fingerprint, addr, edge, connected, monitors
        case allowControl = "allow_control"
        case acceptsInput = "accepts_input"
        case audioPeer = "audio_peer"
        case remoteAddr = "remote_addr"
        case latencyMs = "latency_ms"
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        name = try c.decode(String.self, forKey: .name)
        fingerprint = try c.decodeIfPresent(String.self, forKey: .fingerprint) ?? ""
        addr = try c.decodeIfPresent(String.self, forKey: .addr)
        edge = try c.decodeIfPresent(String.self, forKey: .edge)
        connected = try c.decodeIfPresent(Bool.self, forKey: .connected) ?? false
        allowControl = try c.decodeIfPresent(Bool.self, forKey: .allowControl) ?? false
        acceptsInput = try c.decodeIfPresent(Bool.self, forKey: .acceptsInput)
        audioPeer = try c.decodeIfPresent(Bool.self, forKey: .audioPeer)
        remoteAddr = try c.decodeIfPresent(String.self, forKey: .remoteAddr)
        latencyMs = try c.decodeIfPresent(Int.self, forKey: .latencyMs)
        monitors = (try? c.decodeIfPresent([MonitorInfo].self, forKey: .monitors)) ?? []
    }

    public init(name: String, fingerprint: String = "", addr: String? = nil, edge: String? = nil,
                connected: Bool = false, remoteAddr: String? = nil, latencyMs: Int? = nil,
                monitors: [MonitorInfo] = []) {
        self.name = name; self.fingerprint = fingerprint; self.addr = addr; self.edge = edge
        self.connected = connected; self.remoteAddr = remoteAddr; self.latencyMs = latencyMs
        self.monitors = monitors
    }
}

public struct Focus: Sendable, Decodable, Equatable {
    public var isRemote: Bool
    public var peer: String?

    enum CodingKeys: String, CodingKey { case location = "where", peer }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        isRemote = (try c.decodeIfPresent(String.self, forKey: .location)) == "remote"
        peer = try c.decodeIfPresent(String.self, forKey: .peer)
    }

    public init(isRemote: Bool, peer: String? = nil) { self.isRemote = isRemote; self.peer = peer }
}

/// Whether an app holds Secure Event Input, which pauses key sharing.
public struct SecureInput: Sendable, Decodable, Equatable {
    public var active: Bool
    public var app: String?
    /// An edge hit was refused while this app held secure input.
    public var blocked: Bool

    public init(active: Bool = false, app: String? = nil, blocked: Bool = false) {
        self.active = active; self.app = app; self.blocked = blocked
    }

    enum CodingKeys: String, CodingKey { case active, app, blocked }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        active = try c.decodeIfPresent(Bool.self, forKey: .active) ?? false
        app = try c.decodeIfPresent(String.self, forKey: .app)
        blocked = try c.decodeIfPresent(Bool.self, forKey: .blocked) ?? false
    }

    /// The menu line, or nil while secure input is off.
    public var notice: String? {
        guard active else { return nil }
        return "Paused: \(app ?? "An app") is using secure input"
    }
}

/// The `status` command result and the payload of `status` events.
public struct Status: Sendable, Decodable, Equatable {
    public var name: String
    public var fingerprint: String
    public var role: String
    public var input: Bool
    public var displays: [MonitorInfo]
    public var peers: [PeerInfo]
    public var seams: [SeamRuleInfo]
    /// Non-nil when the daemon sent a `seams` field that could not be decoded.
    /// Callers should refuse destructive bulk `set_seams` writes while set.
    public var seamsDecodeError: String?
    public var receivingFrom: String?
    public var focus: Focus
    public var secureInput: SecureInput
    public var features: [String: Bool]
    public var permissions: [String: Bool]
    /// Audio modes and call state; nil from a daemon without audio modes.
    public var audio: AudioState?

    enum CodingKeys: String, CodingKey { case name, fingerprint, role, input, displays, peers, seams, focus, features, permissions, audio
        case receivingFrom = "receiving_from"
        case secureInput = "secure_input"
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        name = try c.decodeIfPresent(String.self, forKey: .name) ?? ""
        fingerprint = try c.decodeIfPresent(String.self, forKey: .fingerprint) ?? ""
        role = try c.decodeIfPresent(String.self, forKey: .role) ?? "source"
        input = try c.decodeIfPresent(Bool.self, forKey: .input) ?? false
        displays = (try? c.decodeIfPresent([MonitorInfo].self, forKey: .displays)) ?? []
        peers = try c.decodeIfPresent([PeerInfo].self, forKey: .peers) ?? []
        if c.contains(.seams), (try? c.decodeNil(forKey: .seams)) != true {
            do {
                seams = try c.decode([SeamRuleInfo].self, forKey: .seams)
                seamsDecodeError = nil
            } catch {
                seams = []
                seamsDecodeError = error.localizedDescription
            }
        } else {
            seams = []
            seamsDecodeError = nil
        }
        receivingFrom = try c.decodeIfPresent(String.self, forKey: .receivingFrom)
        focus = try c.decodeIfPresent(Focus.self, forKey: .focus) ?? Focus(isRemote: false)
        secureInput = try c.decodeIfPresent(SecureInput.self, forKey: .secureInput) ?? SecureInput()
        features = try c.decodeIfPresent([String: Bool].self, forKey: .features) ?? [:]
        permissions = try c.decodeIfPresent([String: Bool].self, forKey: .permissions) ?? [:]
        audio = try? c.decodeIfPresent(AudioState.self, forKey: .audio)
    }

    public init(name: String, fingerprint: String = "", role: String = "source", input: Bool = true,
                displays: [MonitorInfo] = [], peers: [PeerInfo] = [], seams: [SeamRuleInfo] = [],
                seamsDecodeError: String? = nil,
                focus: Focus = Focus(isRemote: false), secureInput: SecureInput = SecureInput(),
                features: [String: Bool] = [:], permissions: [String: Bool] = [:], audio: AudioState? = nil) {
        self.name = name; self.fingerprint = fingerprint; self.role = role; self.input = input
        self.displays = displays; self.peers = peers; self.seams = seams
        self.seamsDecodeError = seamsDecodeError; self.focus = focus
        self.secureInput = secureInput; self.features = features; self.permissions = permissions; self.audio = audio
    }
}

public struct Hello: Sendable, Decodable, Equatable {
    public var api: Int
    public var version: String
    public var proto: Int?
    public var role: String?
}

extension PeerInfo {
    /// The active endpoint can differ from the saved address, especially for incoming connections.
    public var addressDescription: String {
        let saved = addr.map { "Dial \($0)" } ?? "Incoming only"
        guard connected, let remoteAddr else { return saved }
        return remoteAddr == addr ? remoteAddr : "\(remoteAddr) · \(saved)"
    }

    /// Omit untouched fields so saving one change cannot undo another client's edit.
    public func updateParams(address: String?, edge: String?) -> [String: JSONValue] {
        var params: [String: JSONValue] = ["name": .string(name)]
        if address != addr { params["addr"] = address.map(JSONValue.string) ?? .null }
        if edge != self.edge { params["edge"] = edge.map(JSONValue.string) ?? .null }
        return params
    }
}
