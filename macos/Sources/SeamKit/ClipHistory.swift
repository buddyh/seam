import Foundation
import Observation

/// One clipboard history entry as the daemon lists it (docs/CONTROL.md,
/// `clip_history`). Only metadata: the item itself stays in the daemon.
public struct ClipItem: Sendable, Decodable, Equatable, Identifiable {
    public var id: Int
    /// `text` or `png`. Unknown kinds are shown as text without a preview.
    public var kind: String
    /// The machine it was copied on.
    public var source: String
    /// True when `source` is this Mac.
    public var local: Bool
    public var time: Date
    public var bytes: Int
    public var preview: String?
    public var width: Int?
    public var height: Int?

    enum CodingKeys: String, CodingKey { case id, kind, source, local, time, bytes, preview, width, height }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decode(Int.self, forKey: .id)
        kind = try c.decodeIfPresent(String.self, forKey: .kind) ?? "text"
        source = try c.decodeIfPresent(String.self, forKey: .source) ?? ""
        local = try c.decodeIfPresent(Bool.self, forKey: .local) ?? false
        let ms = try c.decodeIfPresent(Double.self, forKey: .time) ?? 0
        time = Date(timeIntervalSince1970: ms / 1000)
        bytes = try c.decodeIfPresent(Int.self, forKey: .bytes) ?? 0
        preview = try c.decodeIfPresent(String.self, forKey: .preview)
        width = try c.decodeIfPresent(Int.self, forKey: .width)
        height = try c.decodeIfPresent(Int.self, forKey: .height)
    }

    public init(id: Int, kind: String = "text", source: String, local: Bool, time: Date, bytes: Int = 0,
                preview: String? = nil, width: Int? = nil, height: Int? = nil) {
        self.id = id; self.kind = kind; self.source = source; self.local = local; self.time = time
        self.bytes = bytes; self.preview = preview; self.width = width; self.height = height
    }

    public var isImage: Bool { kind == "png" }

    /// SF Symbol for the kind.
    public var symbol: String { isImage ? "photo" : "doc.plaintext" }

    /// One line to show: the text preview, or the image size.
    public var title: String {
        if isImage {
            if let w = width, let h = height { return "Image \(w) x \(h)" }
            return "Image"
        }
        let p = preview ?? ""
        return p.isEmpty ? "Text" : p
    }

    /// Where and when: "linux-box, 5 min ago".
    public func detail(now: Date = Date()) -> String {
        "\(source), \(ClipFormat.age(of: time, now: now))"
    }
}

/// The `clip_history` reply and event.
public struct ClipHistory: Sendable, Decodable, Equatable {
    /// How many items the daemon keeps. 0 means the history is off.
    public var limit: Int
    /// Newest first.
    public var items: [ClipItem]

    enum CodingKeys: String, CodingKey { case limit, items }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        limit = try c.decodeIfPresent(Int.self, forKey: .limit) ?? 0
        // One undecodable item must not hide the rest.
        let raw = try c.decodeIfPresent([JSONValue].self, forKey: .items) ?? []
        items = raw.compactMap { try? $0.decode(ClipItem.self) }
    }

    public init(limit: Int, items: [ClipItem]) { self.limit = limit; self.items = items }

    public static let empty = ClipHistory(limit: 0, items: [])

    /// Items whose preview or source contains every word of `query`, ignoring
    /// case and accents. Images also match "image". An empty query matches all.
    public func matching(_ query: String) -> [ClipItem] {
        let words = query.split(whereSeparator: \.isWhitespace).map(String.init)
        guard !words.isEmpty else { return items }
        return items.filter { item in
            let hay = [item.title, item.source, item.isImage ? "image" : ""].joined(separator: " ")
            return words.allSatisfy { hay.range(of: $0, options: [.caseInsensitive, .diacriticInsensitive]) != nil }
        }
    }
}

public enum ClipFormat {
    /// "just now", "45 s ago", "5 min ago", "3 h ago", "2 d ago".
    public static func age(of time: Date, now: Date) -> String {
        let s = max(0, Int(now.timeIntervalSince(time)))
        switch s {
        case ..<5: return "just now"
        case ..<60: return "\(s) s ago"
        case ..<3600: return "\(s / 60) min ago"
        case ..<86400: return "\(s / 3600) h ago"
        default: return "\(s / 86400) d ago"
        }
    }
}

/// The clipboard history as the app shows it. Fed by control events; asks
/// the daemon for the list when the connection comes up.
@MainActor @Observable
public final class ClipHistoryStore {
    public private(set) var history = ClipHistory.empty
    /// The last failed command, for display.
    public var lastError: String?
    /// Monotonic token incremented on each presentation lifecycle change so
    /// asynchronous picker actions can detect stale completions.
    public private(set) var presentationToken: UInt64 = 0
    @ObservationIgnored private let client: ControlClient
    @ObservationIgnored private var stateGeneration: UInt64 = 0

    public init(client: ControlClient) { self.client = client }

    public var items: [ClipItem] { history.items }
    public var isOff: Bool { history.limit == 0 }

    /// Starts a new picker presentation and returns its generation token.
    @discardableResult
    public func beginPresentation() -> UInt64 {
        presentationToken &+= 1
        lastError = nil
        return presentationToken
    }

    /// Invalidates the current presentation token when the picker closes.
    public func endPresentation() {
        presentationToken &+= 1
    }

    /// True when `token` still matches the active presentation.
    public func isCurrentPresentation(_ token: UInt64) -> Bool {
        presentationToken == token
    }

    public func apply(_ event: ControlEvent) {
        switch event {
        case .connected:
            Task { await refresh() }
        case .clipHistory(let h):
            stateGeneration &+= 1
            history = h
            lastError = nil
        case .disconnected:
            stateGeneration &+= 1
            history = .empty
        default: break
        }
    }

    public func refresh() async {
        stateGeneration &+= 1
        let gen = stateGeneration
        do {
            let fresh = try await client.request("clip_history").decode(ClipHistory.self)
            guard stateGeneration == gen else { return }
            history = fresh
            lastError = nil
        } catch {
            guard stateGeneration == gen else { return }
            lastError = error.localizedDescription
        }
    }

    /// Puts the item on this Mac's clipboard. It syncs to the peer as usual.
    @discardableResult
    public func copy(_ item: ClipItem) async -> Bool {
        do {
            try await client.request("clip_copy", ["item": .number(Double(item.id))])
            lastError = nil
            return true
        } catch {
            lastError = error.localizedDescription
            return false
        }
    }

    public func clear() async {
        do {
            try await client.request("clip_clear")
            stateGeneration &+= 1
            lastError = nil
            history.items = []  // the event that follows says the same
        } catch {
            lastError = error.localizedDescription
        }
    }
}
