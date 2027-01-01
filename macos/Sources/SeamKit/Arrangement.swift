import Foundation

/// A screen edge on either the local Mac or a peer machine.
public enum SeamEdge: String, CaseIterable, Sendable, Codable, Equatable, Identifiable {
    case left, right, top, bottom

    public var id: String { rawValue }

    public var opposite: SeamEdge {
        switch self {
        case .left: .right
        case .right: .left
        case .top: .bottom
        case .bottom: .top
        }
    }

    public var label: String {
        switch self {
        case .left: "Left"
        case .right: "Right"
        case .top: "Top"
        case .bottom: "Bottom"
        }
    }

    public var isHorizontal: Bool { self == .top || self == .bottom }
}

/// One online display in logical top-left-origin coordinates.
public struct MonitorInfo: Sendable, Codable, Equatable, Identifiable {
    public var id: String
    public var name: String
    public var x: Double
    public var y: Double
    public var width: Double
    public var height: Double
    public var scale: Double
    public var primary: Bool

    enum CodingKeys: String, CodingKey {
        case id, name, x, y, width, height, scale, primary
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decode(String.self, forKey: .id)
        name = try c.decodeIfPresent(String.self, forKey: .name) ?? id
        x = try c.decodeIfPresent(Double.self, forKey: .x) ?? 0
        y = try c.decodeIfPresent(Double.self, forKey: .y) ?? 0
        width = max(1, try c.decodeIfPresent(Double.self, forKey: .width) ?? 1920)
        height = max(1, try c.decodeIfPresent(Double.self, forKey: .height) ?? 1080)
        scale = try c.decodeIfPresent(Double.self, forKey: .scale) ?? 1.0
        primary = try c.decodeIfPresent(Bool.self, forKey: .primary) ?? false
    }

    public init(id: String, name: String, x: Double, y: Double, width: Double, height: Double,
                scale: Double = 1.0, primary: Bool = false) {
        self.id = id; self.name = name; self.x = x; self.y = y
        self.width = max(1, width); self.height = max(1, height); self.scale = scale; self.primary = primary
    }

    public var rect: DisplayRect { DisplayRect(x: x, y: y, width: width, height: height) }

    public var resolutionLabel: String {
        let base = "\(Int(width.rounded())) \u{00D7} \(Int(height.rounded()))"
        if abs(scale - 1.0) > 0.01 {
            let s = scale.rounded() == scale ? "\(Int(scale))x" : String(format: "%.2gx", scale)
            return "\(base) @\(s)"
        }
        return base
    }
}

/// Live resolution state of one configured seam rule.
public enum SeamRuleStatus: String, Sendable, Codable, Equatable {
    case active
    case sourceDisconnected = "source_disconnected"
    case inputOff = "input_off"
    case peerOffline = "peer_offline"
    case targetDisconnected = "target_disconnected"

    public var label: String {
        switch self {
        case .active: "Active"
        case .sourceDisconnected: "Mac display disconnected"
        case .inputOff: "Peer input off"
        case .peerOffline: "Peer offline"
        case .targetDisconnected: "Peer display disconnected"
        }
    }
}

/// One persisted transition rule linking an edge segment of a Mac monitor to
/// an edge segment of a peer's monitor (or whole screen layout).
public struct SeamRuleInfo: Sendable, Codable, Equatable {
    public var monitor: String
    public var monitorName: String?
    public var edge: SeamEdge
    public var start: Double
    public var end: Double
    public var peer: String
    public var peerMonitor: String?
    public var peerMonitorName: String?
    public var peerEdge: SeamEdge
    public var peerStart: Double
    public var peerEnd: Double
    public var active: Bool
    public var status: SeamRuleStatus

    enum CodingKeys: String, CodingKey {
        case monitor
        case monitorName = "monitor_name"
        case edge, start, end, peer
        case peerMonitor = "peer_monitor"
        case peerMonitorName = "peer_monitor_name"
        case peerEdge = "peer_edge"
        case peerStart = "peer_start"
        case peerEnd = "peer_end"
        case active, status
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        monitor = try c.decode(String.self, forKey: .monitor)
        monitorName = try c.decodeIfPresent(String.self, forKey: .monitorName)
        edge = try c.decode(SeamEdge.self, forKey: .edge)
        start = try c.decodeIfPresent(Double.self, forKey: .start) ?? 0.0
        end = try c.decodeIfPresent(Double.self, forKey: .end) ?? 1.0
        peer = try c.decode(String.self, forKey: .peer)
        peerMonitor = try c.decodeIfPresent(String.self, forKey: .peerMonitor)
        peerMonitorName = try c.decodeIfPresent(String.self, forKey: .peerMonitorName)
        peerEdge = try c.decodeIfPresent(SeamEdge.self, forKey: .peerEdge) ?? edge.opposite
        peerStart = try c.decodeIfPresent(Double.self, forKey: .peerStart) ?? 0.0
        peerEnd = try c.decodeIfPresent(Double.self, forKey: .peerEnd) ?? 1.0
        active = try c.decodeIfPresent(Bool.self, forKey: .active) ?? false
        status = try c.decodeIfPresent(SeamRuleStatus.self, forKey: .status) ?? .peerOffline
    }

    public init(
        monitor: String,
        monitorName: String? = nil,
        edge: SeamEdge,
        start: Double = 0.0,
        end: Double = 1.0,
        peer: String,
        peerMonitor: String? = nil,
        peerMonitorName: String? = nil,
        peerEdge: SeamEdge? = nil,
        peerStart: Double = 0.0,
        peerEnd: Double = 1.0,
        active: Bool = false,
        status: SeamRuleStatus = .peerOffline
    ) {
        self.monitor = monitor
        self.monitorName = monitorName
        self.edge = edge
        self.start = start
        self.end = end
        self.peer = peer
        self.peerMonitor = peerMonitor
        self.peerMonitorName = peerMonitorName
        self.peerEdge = peerEdge ?? edge.opposite
        self.peerStart = peerStart
        self.peerEnd = peerEnd
        self.active = active
        self.status = status
    }

    /// True when the editable rule geometry matches `other` (ignoring live status).
    public func matchesRule(_ other: SeamRuleInfo) -> Bool {
        monitor == other.monitor
            && edge == other.edge
            && abs(start - other.start) < 1e-4
            && abs(end - other.end) < 1e-4
            && peer == other.peer
            && peerMonitor == other.peerMonitor
            && peerEdge == other.peerEdge
            && abs(peerStart - other.peerStart) < 1e-4
            && abs(peerEnd - other.peerEnd) < 1e-4
    }

    public func toJSON() -> JSONValue {
        var obj: [String: JSONValue] = [
            "monitor": .string(monitor),
            "edge": .string(edge.rawValue),
            "start": .number(start),
            "end": .number(end),
            "peer": .string(peer),
            "peer_edge": .string(peerEdge.rawValue),
            "peer_start": .number(peerStart),
            "peer_end": .number(peerEnd),
        ]
        if let monitorName, !monitorName.isEmpty { obj["monitor_name"] = .string(monitorName) }
        if let peerMonitor, !peerMonitor.isEmpty { obj["peer_monitor"] = .string(peerMonitor) }
        if let peerMonitorName, !peerMonitorName.isEmpty { obj["peer_monitor_name"] = .string(peerMonitorName) }
        return .object(obj)
    }

    /// Encodes a full rule list into the parameters of `set_seams`.
    public static func setSeamsParams(_ rules: [SeamRuleInfo]) -> [String: JSONValue] {
        ["seams": .array(rules.map { $0.toJSON() })]
    }
}

/// A 2D rectangle in logical display coordinates (top-left origin).
public struct DisplayRect: Sendable, Equatable {
    public var x: Double
    public var y: Double
    public var width: Double
    public var height: Double

    public init(x: Double, y: Double, width: Double, height: Double) {
        self.x = x; self.y = y; self.width = width; self.height = height
    }

    public var minX: Double { x }
    public var maxX: Double { x + width }
    public var minY: Double { y }
    public var maxY: Double { y + height }
    public var midX: Double { x + width / 2 }
    public var midY: Double { y + height / 2 }

    public func contains(x px: Double, y py: Double) -> Bool {
        px >= x && px < x + width && py >= y && py < y + height
    }
}

/// Result of snapping a dragged peer monitor tile onto a local Mac monitor edge.
public struct SnapResult: Sendable, Equatable {
    public var monitorId: String
    public var monitorName: String
    public var edge: SeamEdge
    public var start: Double
    public var end: Double
    public var peerEdge: SeamEdge
    public var tileRect: DisplayRect
}

/// Validation result for a set of draft seam rules.
public struct SeamValidation: Sendable, Equatable {
    public var errors: [String]
    public var warnings: [String]
    public var isValid: Bool { errors.isEmpty }
}

/// Uniform aspect-preserving projection from logical display coordinates to a canvas viewport.
public struct ArrangementProjection: Sendable, Equatable {
    public var scale: Double
    public var offsetX: Double
    public var offsetY: Double
    public var worldBounds: DisplayRect

    public init(scale: Double, offsetX: Double, offsetY: Double, worldBounds: DisplayRect) {
        self.scale = scale
        self.offsetX = offsetX
        self.offsetY = offsetY
        self.worldBounds = worldBounds
    }

    public func toView(_ r: DisplayRect) -> DisplayRect {
        DisplayRect(
            x: r.x * scale + offsetX,
            y: r.y * scale + offsetY,
            width: r.width * scale,
            height: r.height * scale
        )
    }

    public func toViewPoint(x: Double, y: Double) -> (x: Double, y: Double) {
        (x * scale + offsetX, y * scale + offsetY)
    }

    public func toWorldDelta(dx: Double, dy: Double) -> (dx: Double, dy: Double) {
        let s = max(scale, 1e-9)
        return (dx / s, dy / s)
    }
}

/// Pure geometry and validation helpers for the visual Displays arrangement UI.
public enum ArrangementLayout {
    public static let minSpan: Double = 0.02
    public static let maxSeams: Int = 64
    public static let defaultPeerSize = (width: 1920.0, height: 1080.0)
    private static let eps: Double = 1e-6

    /// Builds an aspect-preserving canvas projection using independent X/Y world
    /// padding so wide multi-monitor layouts do not suffer excessive vertical
    /// whitespace and tile shrinkage.
    public static func makeProjection(
        rects: [DisplayRect],
        viewportWidth: Double,
        viewportHeight: Double,
        padding: Double = 12.0,
        worldPaddingXFraction: Double = 0.08,
        worldPaddingYFraction: Double = 0.10,
        minWorldPadding: Double = 120.0
    ) -> ArrangementProjection {
        let effective = rects.isEmpty ? [DisplayRect(x: 0, y: 0, width: 1920, height: 1080)] : rects
        let minX = effective.map(\.minX).min() ?? 0
        let minY = effective.map(\.minY).min() ?? 0
        let maxX = effective.map(\.maxX).max() ?? 1920
        let maxY = effective.map(\.maxY).max() ?? 1080
        let spanX = max(1.0, maxX - minX)
        let spanY = max(1.0, maxY - minY)
        let padX = max(spanX * worldPaddingXFraction, minWorldPadding)
        let padY = max(spanY * worldPaddingYFraction, minWorldPadding)
        let worldBounds = DisplayRect(
            x: minX - padX,
            y: minY - padY,
            width: spanX + padX * 2.0,
            height: spanY + padY * 2.0
        )
        let availW = max(1.0, viewportWidth - padding * 2.0)
        let availH = max(1.0, viewportHeight - padding * 2.0)
        let scale = min(availW / worldBounds.width, availH / worldBounds.height)
        let contentW = worldBounds.width * scale
        let contentH = worldBounds.height * scale
        let offsetX = (viewportWidth - contentW) / 2.0 - worldBounds.x * scale
        let offsetY = (viewportHeight - contentH) / 2.0 - worldBounds.y * scale
        return ArrangementProjection(scale: scale, offsetX: offsetX, offsetY: offsetY, worldBounds: worldBounds)
    }

    /// Canonicalizes a local monitor selector for overlap comparison.
    public static func canonicalLocalMonitor(_ selector: String, in displays: [MonitorInfo]) -> String {
        if selector.caseInsensitiveCompare("main") == .orderedSame
            || selector.caseInsensitiveCompare("primary") == .orderedSame {
            return (displays.first(where: \.primary) ?? displays.first)?.id ?? "main"
        }
        return selector
    }

    /// Canonicalizes a remote monitor selector (`nil`, empty, `"any"`, `"layout"`,
    /// or `"default"` map to `nil`, representing the peer's whole layout).
    public static func canonicalRemoteMonitor(_ selector: String?) -> String? {
        guard let raw = selector, !raw.isEmpty else { return nil }
        if raw.caseInsensitiveCompare("any") == .orderedSame
            || raw.caseInsensitiveCompare("layout") == .orderedSame
            || raw.caseInsensitiveCompare("default") == .orderedSame {
            return nil
        }
        if raw.caseInsensitiveCompare("main") == .orderedSame
            || raw.caseInsensitiveCompare("primary") == .orderedSame {
            return "main"
        }
        return raw
    }

    /// Canonicalizes a remote monitor selector against a peer's online monitors so
    /// `"main"` / `"primary"` resolve to the primary monitor's concrete ID.
    public static func canonicalRemoteMonitor(_ selector: String?, in peer: PeerInfo?) -> String? {
        guard let canonical = canonicalRemoteMonitor(selector) else { return nil }
        if canonical == "main", let resolved = resolveRemoteMonitor(canonical, in: peer) {
            return resolved.id
        }
        return canonical
    }

    /// True when `id` is a synthetic single-screen placeholder from an older sink
    /// and should not be persisted as an explicit `peer_monitor`.
    public static func isSyntheticMonitorId(_ id: String) -> Bool {
        id.caseInsensitiveCompare("default") == .orderedSame || id.caseInsensitiveCompare("layout") == .orderedSame
    }

    /// Resolves a rule's source monitor against the currently online Mac displays.
    public static func resolveLocalMonitor(_ selector: String, in displays: [MonitorInfo]) -> MonitorInfo? {
        if selector.caseInsensitiveCompare("main") == .orderedSame
            || selector.caseInsensitiveCompare("primary") == .orderedSame {
            return displays.first(where: \.primary) ?? displays.first
        }
        return displays.first(where: { $0.id == selector })
    }

    /// Resolves a remote monitor selector against a peer's online monitors.
    /// `"main"` and `"primary"` (case-insensitive) resolve to the peer's primary
    /// monitor (falling back to its first monitor). Whole-layout selectors
    /// (`nil`, empty, `"any"`, `"layout"`, `"default"`) return `nil`.
    public static func resolveRemoteMonitor(_ selector: String?, in peer: PeerInfo?) -> MonitorInfo? {
        guard let peer, !peer.monitors.isEmpty else { return nil }
        guard let canonical = canonicalRemoteMonitor(selector) else { return nil }
        if canonical == "main" {
            let real = peer.monitors.filter { !isSyntheticMonitorId($0.id) }
            let pool = real.isEmpty ? peer.monitors : real
            return pool.first(where: \.primary) ?? pool.first
        }
        return peer.monitors.first(where: { $0.id == canonical })
    }

    /// True when `selector` targets the whole peer layout or resolves to an online
    /// monitor on `peer`.
    public static func isRemoteMonitorOnline(_ selector: String?, in peer: PeerInfo?) -> Bool {
        guard let pm = canonicalRemoteMonitor(selector) else { return true }
        return resolveRemoteMonitor(pm, in: peer) != nil
    }

    /// Formats a remote monitor label for menus and pickers, omitting the
    /// duplicate `id — name` prefix when `id` and `name` match case-insensitively.
    public static func formatRemoteMonitorLabel(_ monitor: MonitorInfo) -> String {
        let trimmedId = monitor.id.trimmingCharacters(in: .whitespacesAndNewlines)
        let trimmedName = monitor.name.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmedName.isEmpty || trimmedId.caseInsensitiveCompare(trimmedName) == .orderedSame {
            let base = trimmedId.isEmpty ? trimmedName : trimmedId
            return "\(base) (\(monitor.resolutionLabel))"
        }
        return "\(trimmedId) \u{2014} \(trimmedName) (\(monitor.resolutionLabel))"
    }

    /// Logical size of the destination surface (specific remote monitor, peer
    /// bounding box, or fallback 1920x1080 when offline).
    public static func peerSurfaceSize(peer: PeerInfo?, monitorId: String?) -> (width: Double, height: Double) {
        guard let peer, !peer.monitors.isEmpty else { return defaultPeerSize }
        if let m = resolveRemoteMonitor(monitorId, in: peer) {
            return (m.width, m.height)
        }
        let minX = peer.monitors.map(\.x).min() ?? 0
        let minY = peer.monitors.map(\.y).min() ?? 0
        let maxX = peer.monitors.map { $0.x + $0.width }.max() ?? defaultPeerSize.width
        let maxY = peer.monitors.map { $0.y + $0.height }.max() ?? defaultPeerSize.height
        return (max(1, maxX - minX), max(1, maxY - minY))
    }

    /// Computes a peer tile's world rectangle flush against `source` on `edge`,
    /// aligning the source segment midpoint `[start, end]` with the return segment
    /// midpoint `[peerStart, peerEnd]`.
    public static func alignedPeerRect(
        source: MonitorInfo,
        edge: SeamEdge,
        start: Double,
        end: Double,
        peerSize: (width: Double, height: Double),
        peerStart: Double = 0.0,
        peerEnd: Double = 1.0
    ) -> DisplayRect {
        let segMid = (start + end) / 2.0
        let peerMid = (peerStart + peerEnd) / 2.0
        switch edge {
        case .bottom:
            return DisplayRect(
                x: source.x + segMid * source.width - peerMid * peerSize.width,
                y: source.y + source.height,
                width: peerSize.width,
                height: peerSize.height
            )
        case .top:
            return DisplayRect(
                x: source.x + segMid * source.width - peerMid * peerSize.width,
                y: source.y - peerSize.height,
                width: peerSize.width,
                height: peerSize.height
            )
        case .right:
            return DisplayRect(
                x: source.x + source.width,
                y: source.y + segMid * source.height - peerMid * peerSize.height,
                width: peerSize.width,
                height: peerSize.height
            )
        case .left:
            return DisplayRect(
                x: source.x - peerSize.width,
                y: source.y + segMid * source.height - peerMid * peerSize.height,
                width: peerSize.width,
                height: peerSize.height
            )
        }
    }

    /// Computes where a peer tile sits in world display coordinates for `rule`.
    public static func peerTileRect(
        for rule: SeamRuleInfo,
        localDisplays: [MonitorInfo],
        peers: [PeerInfo]
    ) -> DisplayRect {
        let src = resolveLocalMonitor(rule.monitor, in: localDisplays)
            ?? localDisplays.first(where: \.primary)
            ?? localDisplays.first
            ?? MonitorInfo(id: "main", name: "Main Display", x: 0, y: 0, width: 1920, height: 1080, primary: true)
        let peerInfo = peers.first(where: { $0.name == rule.peer })
        let size = peerSurfaceSize(peer: peerInfo, monitorId: rule.peerMonitor)
        return alignedPeerRect(
            source: src,
            edge: rule.edge,
            start: rule.start,
            end: rule.end,
            peerSize: size,
            peerStart: rule.peerStart,
            peerEnd: rule.peerEnd
        )
    }

    /// Returns sorted, disjoint normalized `[0, 1]` intervals along `edge` of `mon`
    /// that are not covered by any neighboring Mac display.
    public static func exposedIntervals(
        for mon: MonitorInfo,
        edge: SeamEdge,
        in displays: [MonitorInfo],
        reserved: [(Double, Double)] = []
    ) -> [ClosedRange<Double>] {
        let edgeLen = edge.isHorizontal ? mon.width : mon.height
        guard edgeLen > eps else { return [] }

        var blocked = reserved
        for other in displays where other.id != mon.id {
            let touchesEdge: Bool
            let rawLo: Double
            let rawHi: Double
            switch edge {
            case .right:
                let probeX = mon.x + mon.width + 1.0
                touchesEdge = other.x <= probeX && probeX < other.x + other.width
                rawLo = (other.y - mon.y) / mon.height
                rawHi = (other.y + other.height - mon.y) / mon.height
            case .left:
                let probeX = mon.x - 1.0
                touchesEdge = other.x <= probeX && probeX < other.x + other.width
                rawLo = (other.y - mon.y) / mon.height
                rawHi = (other.y + other.height - mon.y) / mon.height
            case .bottom:
                let probeY = mon.y + mon.height + 1.0
                touchesEdge = other.y <= probeY && probeY < other.y + other.height
                rawLo = (other.x - mon.x) / mon.width
                rawHi = (other.x + other.width - mon.x) / mon.width
            case .top:
                let probeY = mon.y - 1.0
                touchesEdge = other.y <= probeY && probeY < other.y + other.height
                rawLo = (other.x - mon.x) / mon.width
                rawHi = (other.x + other.width - mon.x) / mon.width
            }
            guard touchesEdge else { continue }
            let lo = max(0.0, min(1.0, rawLo))
            let hi = max(0.0, min(1.0, rawHi))
            if hi - lo > eps {
                blocked.append((lo, hi))
            }
        }

        guard !blocked.isEmpty else { return [0.0...1.0] }
        blocked.sort { $0.0 < $1.0 }

        var merged: [(Double, Double)] = []
        for interval in blocked {
            if let last = merged.last, interval.0 <= last.1 + eps {
                merged[merged.count - 1].1 = max(last.1, interval.1)
            } else {
                merged.append(interval)
            }
        }

        var exposed: [ClosedRange<Double>] = []
        var cursor = 0.0
        for (lo, hi) in merged {
            if lo - cursor > eps {
                exposed.append(cursor...lo)
            }
            cursor = max(cursor, hi)
        }
        if 1.0 - cursor > eps {
            exposed.append(cursor...1.0)
        }
        return exposed
    }

    /// True if any portion of `[start, end]` on `edge` of `mon` is covered by another Mac display.
    public static func edgeBlockedByLocalNeighbor(
        monitor mon: MonitorInfo,
        edge: SeamEdge,
        start: Double,
        end: Double,
        in displays: [MonitorInfo]
    ) -> Bool {
        let exposed = exposedIntervals(for: mon, edge: edge, in: displays)
        return !exposed.contains { $0.lowerBound <= start + eps && $0.upperBound >= end - eps }
    }

    /// Resolves the return edge when a seam moves to `newEdge`. Automatically flips
    /// to `newEdge.opposite` only when the previous return edge was already the
    /// default opposite of `previousEdge`; preserves custom user selections.
    public static func resolvedPeerEdge(
        previousEdge: SeamEdge?,
        previousPeerEdge: SeamEdge?,
        newEdge: SeamEdge
    ) -> SeamEdge {
        if let previousEdge, let previousPeerEdge, previousPeerEdge != previousEdge.opposite {
            return previousPeerEdge
        }
        return newEdge.opposite
    }

    /// Snaps a dragged peer tile onto the nearest exposed outer edge interval of
    /// any online Mac monitor and derives the resulting seam segment. Returns `nil`
    /// if no exposed candidate lies within `maxWorldDistance` (defaulting to
    /// `max(dragged.width, dragged.height) * 1.1`).
    public static func snapPeerTile(
        dragged: DisplayRect,
        localDisplays: [MonitorInfo],
        existingRule: SeamRuleInfo? = nil,
        maxWorldDistance: Double? = nil
    ) -> SnapResult? {
        guard !localDisplays.isEmpty else { return nil }
        let cutoff = maxWorldDistance ?? max(dragged.width, dragged.height) * 1.1
        let peerStart = existingRule?.peerStart ?? 0.0
        let peerEnd = existingRule?.peerEnd ?? 1.0
        let peerMid = (peerStart + peerEnd) / 2.0

        var best: (score: Double, result: SnapResult)?
        for mon in localDisplays {
            for edge in SeamEdge.allCases {
                let exposed = exposedIntervals(for: mon, edge: edge, in: localDisplays)
                guard !exposed.isEmpty else { continue }

                let edgeOrigin = edge.isHorizontal ? mon.x : mon.y
                let edgeLength = edge.isHorizontal ? mon.width : mon.height
                let tileSpan = edge.isHorizontal ? dragged.width : dragged.height
                let draggedAlongOrigin = edge.isHorizontal ? dragged.x : dragged.y
                let draggedAnchor = draggedAlongOrigin + peerMid * tileSpan

                for interval in exposed {
                    let rawSpan = interval.upperBound - interval.lowerBound
                    guard rawSpan >= minSpan - eps else { continue }
                    let roundedLo = ceil(interval.lowerBound * 100.0 - 1e-9) / 100.0
                    let roundedHi = floor(interval.upperBound * 100.0 + 1e-9) / 100.0
                    let useRoundedBounds = roundedHi - roundedLo >= minSpan - eps
                    let loBound = useRoundedBounds ? roundedLo : interval.lowerBound
                    let hiBound = useRoundedBounds ? roundedHi : interval.upperBound
                    let availSpan = hiBound - loBound
                    let minSegWidth = min(0.05, availSpan)

                    let intervalMinCoord = edgeOrigin + interval.lowerBound * edgeLength
                    let intervalMaxCoord = edgeOrigin + interval.upperBound * edgeLength
                    let clampedAnchor = min(max(draggedAnchor, intervalMinCoord), intervalMaxCoord)
                    let candOrigin = clampedAnchor - peerMid * tileSpan

                    let rawStart = ((candOrigin + peerStart * tileSpan) - edgeOrigin) / edgeLength
                    let rawEnd = ((candOrigin + peerEnd * tileSpan) - edgeOrigin) / edgeLength

                    var s: Double
                    var e: Double
                    if !useRoundedBounds {
                        s = loBound
                        e = hiBound
                    } else {
                        s = max(loBound, min(hiBound, (rawStart * 100.0).rounded() / 100.0))
                        e = max(loBound, min(hiBound, (rawEnd * 100.0).rounded() / 100.0))
                        if e - s < minSegWidth - eps {
                            let rawMid = max(loBound, min(hiBound, (rawStart + rawEnd) / 2.0))
                            let half = minSegWidth / 2.0
                            let clampedMid = max(loBound + half, min(hiBound - half, rawMid))
                            s = max(loBound, min(hiBound, ((clampedMid - half) * 100.0).rounded() / 100.0))
                            e = max(loBound, min(hiBound, ((clampedMid + half) * 100.0).rounded() / 100.0))
                            if e - s < minSegWidth - eps {
                                if s + minSegWidth <= hiBound + eps {
                                    e = min(hiBound, ceil((s + minSegWidth) * 100.0 - 1e-9) / 100.0)
                                } else {
                                    e = hiBound
                                    s = max(loBound, floor((e - minSegWidth) * 100.0 + 1e-9) / 100.0)
                                }
                            }
                        }
                    }

                    // Match the exact post-release peerTileRect (including return-span midpoint).
                    let alignedRect = alignedPeerRect(
                        source: mon,
                        edge: edge,
                        start: s,
                        end: e,
                        peerSize: (dragged.width, dragged.height),
                        peerStart: peerStart,
                        peerEnd: peerEnd
                    )

                    let dx = alignedRect.midX - dragged.midX
                    let dy = alignedRect.midY - dragged.midY
                    let distance = hypot(dx, dy)
                    guard distance <= cutoff else { continue }

                    let peerEdge = resolvedPeerEdge(
                        previousEdge: existingRule?.edge,
                        previousPeerEdge: existingRule?.peerEdge,
                        newEdge: edge
                    )
                    let snap = SnapResult(
                        monitorId: mon.id,
                        monitorName: mon.name,
                        edge: edge,
                        start: s,
                        end: e,
                        peerEdge: peerEdge,
                        tileRect: alignedRect
                    )
                    if best == nil || distance < best!.score {
                        best = (distance, snap)
                    }
                }
            }
        }
        return best?.result
    }

    /// Clamps a segment start fraction in `[0, 1]` against a fixed `end`, rounding
    /// inward (downward) at the `end - minSpan` limit at 0.01 precision so
    /// `end - result >= minSpan` always holds without mutating `end`.
    public static func clampStart(_ value: Double, end: Double, minSpan: Double = Self.minSpan) -> Double {
        let rounded = (value * 100.0).rounded() / 100.0
        let maxStart = floor((end - minSpan) * 100.0 + 1e-9) / 100.0
        return max(0.0, min(rounded, maxStart))
    }

    /// Clamps a segment end fraction in `[0, 1]` against a fixed `start`, rounding
    /// inward (upward) at the `start + minSpan` limit at 0.01 precision so
    /// `result - start >= minSpan` always holds without mutating `start`.
    public static func clampEnd(_ value: Double, start: Double, minSpan: Double = Self.minSpan) -> Double {
        let rounded = (value * 100.0).rounded() / 100.0
        let minEnd = ceil((start + minSpan) * 100.0 - 1e-9) / 100.0
        return min(1.0, max(rounded, minEnd))
    }

    /// Rounds a segment to clean 1% steps and guarantees `[0, 1]` bounds and minimum width.
    public static func normalizeSegment(start: Double, end: Double, minimumWidth: Double = minSpan) -> (Double, Double) {
        var s = max(0.0, min(1.0, (start * 100.0).rounded() / 100.0))
        var e = max(0.0, min(1.0, (end * 100.0).rounded() / 100.0))
        if e - s < minimumWidth {
            let mid = max(minimumWidth / 2, min(1.0 - minimumWidth / 2, (s + e) / 2))
            s = max(0.0, ((mid - minimumWidth / 2) * 100.0).rounded() / 100.0)
            e = min(1.0, ((mid + minimumWidth / 2) * 100.0).rounded() / 100.0)
            if e - s < minimumWidth {
                if s + minimumWidth <= 1.0 { e = s + minimumWidth }
                else { s = max(0.0, 1.0 - minimumWidth); e = 1.0 }
            }
        }
        return (s, e)
    }

    /// Centered segment matching the proportional size of the peer surface along `edge`.
    public static func matchPeerSegment(
        source: MonitorInfo,
        edge: SeamEdge,
        peer: PeerInfo?,
        peerMonitorId: String?
    ) -> (Double, Double) {
        let pSize = peerSurfaceSize(peer: peer, monitorId: peerMonitorId)
        let srcLen = edge.isHorizontal ? source.width : source.height
        let dstLen = edge.isHorizontal ? pSize.width : pSize.height
        let frac = min(1.0, max(0.10, dstLen / max(1.0, srcLen)))
        let half = frac / 2.0
        return normalizeSegment(start: 0.5 - half, end: 0.5 + half)
    }

    /// Builds a legacy-equivalent preview rule for a peer that still uses `peer.edge`
    /// without explicit `[[seams]]`.
    public static func legacyPreviewRule(peer: PeerInfo, localDisplays: [MonitorInfo]) -> SeamRuleInfo? {
        guard let edgeStr = peer.edge, let edge = SeamEdge(rawValue: edgeStr) else { return nil }
        let mon: MonitorInfo? = switch edge {
        case .right: localDisplays.max(by: { $0.x + $0.width < $1.x + $1.width })
        case .left: localDisplays.min(by: { $0.x < $1.x })
        case .bottom: localDisplays.max(by: { $0.y + $0.height < $1.y + $1.height })
        case .top: localDisplays.min(by: { $0.y < $1.y })
        }
        let chosen = mon ?? localDisplays.first(where: \.primary) ?? localDisplays.first
        return SeamRuleInfo(
            monitor: chosen?.id ?? "main",
            monitorName: chosen?.name,
            edge: edge,
            start: 0.0,
            end: 1.0,
            peer: peer.name,
            peerMonitor: nil,
            peerEdge: edge.opposite,
            peerStart: 0.0,
            peerEnd: 1.0,
            active: peer.connected,
            status: peer.connected ? .active : .peerOffline
        )
    }

    /// Peers with a legacy `edge` that do not yet have any explicit seams.
    public static func legacyFallbackPeers(
        explicitSeams: [SeamRuleInfo],
        peers: [PeerInfo]
    ) -> [PeerInfo] {
        let peersWithExplicit = Set(explicitSeams.map(\.peer))
        return peers.filter {
            ($0.edge.flatMap(SeamEdge.init(rawValue:)) != nil)
                && !peersWithExplicit.contains($0.name)
        }
    }

    /// Returns the effective rules to preview on the canvas: all `explicitSeams`
    /// followed by a per-peer legacy fallback rule for each peer that
    /// has a legacy `edge` and no explicit seams (matching daemon per-peer fallback).
    public static func effectivePreviewRules(
        explicitSeams: [SeamRuleInfo],
        peers: [PeerInfo],
        localDisplays: [MonitorInfo]
    ) -> [SeamRuleInfo] {
        var result = explicitSeams
        for peer in legacyFallbackPeers(explicitSeams: explicitSeams, peers: peers) {
            if let fallback = legacyPreviewRule(peer: peer, localDisplays: localDisplays) {
                result.append(fallback)
            }
        }
        return result
    }

    /// Validates draft rules for overlaps, span limits, and disconnected/blocked warnings.
    public static func validate(
        rules: [SeamRuleInfo],
        localDisplays: [MonitorInfo],
        peers: [PeerInfo]
    ) -> SeamValidation {
        var errors: [String] = []
        var warnings: [String] = []

        if rules.count > maxSeams {
            errors.append("Too many seams (\(rules.count); maximum is \(maxSeams)).")
        }

        for (i, r) in rules.enumerated() {
            let n = i + 1
            if r.end - r.start < minSpan - eps || r.start < -eps || r.end > 1.0 + eps {
                errors.append("Seam \(n): source segment must be at least 2% wide within 0%–100%.")
            }
            if r.peerEnd - r.peerStart < minSpan - eps || r.peerStart < -eps || r.peerEnd > 1.0 + eps {
                errors.append("Seam \(n): destination segment must be at least 2% wide within 0%–100%.")
            }
            if let mon = resolveLocalMonitor(r.monitor, in: localDisplays) {
                if edgeBlockedByLocalNeighbor(monitor: mon, edge: r.edge, start: r.start, end: r.end, in: localDisplays) {
                    warnings.append("Seam \(n): the \(r.edge.label.lowercased()) edge of \(mon.name) meets another Mac display; only exposed outer portions can cross.")
                }
            } else if !localDisplays.isEmpty {
                warnings.append("Seam \(n): Mac display \(r.monitorName ?? r.monitor) is currently disconnected (rule is kept and will resume when reconnected).")
            }
            if let p = peers.first(where: { $0.name == r.peer }) {
                if !p.connected {
                    warnings.append("Seam \(n): \(p.name) is offline.")
                } else if let pm = canonicalRemoteMonitor(r.peerMonitor),
                          resolveRemoteMonitor(pm, in: p) == nil {
                    warnings.append("Seam \(n): display \(r.peerMonitorName ?? pm) on \(p.name) is disconnected.")
                }
            } else {
                errors.append("Seam \(n): peer \(r.peer) is not configured.")
            }
        }

        for i in 0..<rules.count {
            for j in (i + 1)..<rules.count {
                let a = rules[i], b = rules[j]
                let aMon = canonicalLocalMonitor(a.monitor, in: localDisplays)
                let bMon = canonicalLocalMonitor(b.monitor, in: localDisplays)
                if aMon == bMon && a.edge == b.edge && overlaps(a.start, a.end, b.start, b.end) {
                    errors.append("Seam \(j + 1) overlaps Seam \(i + 1) on \(a.monitorName ?? a.monitor) \(a.edge.label.lowercased()) edge.")
                }
                let aPeer = peers.first(where: { $0.name == a.peer })
                let bPeer = peers.first(where: { $0.name == b.peer })
                let aPM = canonicalRemoteMonitor(a.peerMonitor, in: aPeer)
                let bPM = canonicalRemoteMonitor(b.peerMonitor, in: bPeer)
                let sameTarget = a.peer == b.peer && a.peerEdge == b.peerEdge
                    && (aPM == bPM || aPM == nil || bPM == nil)
                if sameTarget && overlaps(a.peerStart, a.peerEnd, b.peerStart, b.peerEnd) {
                    errors.append("Seam \(j + 1) return edge overlaps Seam \(i + 1) on \(a.peer) \(a.peerEdge.label.lowercased()) edge.")
                }
            }
        }
        return SeamValidation(errors: errors, warnings: warnings)
    }

    private static func overlaps(_ aStart: Double, _ aEnd: Double, _ bStart: Double, _ bEnd: Double) -> Bool {
        aStart < bEnd - eps && bStart < aEnd - eps
    }
}
