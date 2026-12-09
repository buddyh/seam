import Foundation
import Testing
@testable import SeamKit

private let ultrawide = MonitorInfo(
    id: "cg:1111:2222:aaaa0001", name: "Ultrawide 40\"",
    x: 0, y: 0, width: 3840, height: 1600, scale: 1.0, primary: true
)
private let portrait = MonitorInfo(
    id: "cg:1111:3333:aaaa0002", name: "Side Display 27\"",
    x: 3840, y: 0, width: 1440, height: 2560, scale: 1.0, primary: false
)
private let portableMonitor = MonitorInfo(
    id: "HDMI-A-1", name: "Portable 15\"",
    x: 0, y: 0, width: 1920, height: 1080, scale: 1.0, primary: true
)
private let linuxPeer = PeerInfo(
    name: "linux-box", fingerprint: String(repeating: "a", count: 64),
    addr: "192.0.2.10:7461", edge: "right", connected: true,
    monitors: [portableMonitor]
)

@Test func decodesDisplaysPeerMonitorsAndSeamsWithOlderDaemonFallback() throws {
    let json = """
    {"name":"mac","fingerprint":"ab","role":"source","input":true,
     "displays":[{"id":"cg:1111:2222:aaaa0001","name":"Ultrawide 40\\"","x":0,"y":0,"width":3840,"height":1600,"scale":1.0,"primary":true}],
     "peers":[{"name":"linux-box","fingerprint":"cd","addr":"192.0.2.10:7461","edge":"right","connected":true,
               "monitors":[{"id":"HDMI-A-1","name":"Portable 15\\"","x":0,"y":0,"width":1920,"height":1080,"scale":1.0,"primary":true}]}],
     "seams":[{"monitor":"cg:1111:2222:aaaa0001","monitor_name":"Ultrawide 40\\"","edge":"bottom","start":0.25,"end":0.75,
               "peer":"linux-box","peer_monitor":"HDMI-A-1","peer_monitor_name":"Portable 15\\"","peer_edge":"top",
               "peer_start":0.0,"peer_end":1.0,"active":true,"status":"active"}],
     "focus":{"where":"local","peer":null},"features":{"clipboard":true},"permissions":{"accessibility":true}}
    """
    let st = try JSONDecoder().decode(Status.self, from: Data(json.utf8))
    #expect(st.displays.count == 1)
    #expect(st.displays[0].name == "Ultrawide 40\"")
    #expect(st.peers[0].monitors.count == 1)
    #expect(st.peers[0].monitors[0].id == "HDMI-A-1")
    #expect(st.seams.count == 1)
    #expect(st.seamsDecodeError == nil)
    #expect(st.seams[0].edge == .bottom && st.seams[0].peerEdge == .top)
    #expect(st.seams[0].start == 0.25 && st.seams[0].end == 0.75)
    #expect(st.seams[0].active && st.seams[0].status == .active)

    // Older daemon omits displays, monitors, seams.
    let legacy = try JSONDecoder().decode(Status.self, from: Data(#"{"name":"mac","peers":[{"name":"linux-box","connected":false}]}"#.utf8))
    #expect(legacy.displays.isEmpty && legacy.seams.isEmpty && legacy.seamsDecodeError == nil && legacy.peers[0].monitors.isEmpty)
}

@Test func draggingPeerBelowCenterOfUltrawideSnapsToBottomCenterSegment() throws {
    let displays = [ultrawide, portrait]
    // Drag linux-box (1920x1080) centered underneath the 3840px Ultrawide 40" monitor.
    let dragged = DisplayRect(x: 960, y: 1650, width: 1920, height: 1080)
    let snap = try #require(ArrangementLayout.snapPeerTile(dragged: dragged, localDisplays: displays))
    #expect(snap.monitorId == ultrawide.id)
    #expect(snap.edge == .bottom)
    #expect(snap.peerEdge == .top)
    // 960 / 3840 = 0.25; (960 + 1920) / 3840 = 0.75
    #expect(abs(snap.start - 0.25) < 0.01)
    #expect(abs(snap.end - 0.75) < 0.01)
    #expect(snap.tileRect.y == ultrawide.height)
}

@Test func snappingAvoidsBlockedInnerEdgeBetweenMacDisplays() throws {
    let displays = [ultrawide, portrait]
    // Drag near the inner boundary x = 3840 between Ultrawide 40" and Side Display 27".
    let dragged = DisplayRect(x: 3820, y: 200, width: 1920, height: 1080)
    let snap = try #require(ArrangementLayout.snapPeerTile(dragged: dragged, localDisplays: displays))
    // Must not snap to Ultrawide's right edge or the blocked upper portion of Side Display's left edge.
    let blocked = ArrangementLayout.edgeBlockedByLocalNeighbor(
        monitor: displays.first(where: { $0.id == snap.monitorId })!,
        edge: snap.edge, start: snap.start, end: snap.end, in: displays
    )
    #expect(!blocked)
}

@Test func matchPeerSegmentCentersProportionally() {
    let (s, e) = ArrangementLayout.matchPeerSegment(source: ultrawide, edge: .bottom, peer: linuxPeer, peerMonitorId: "HDMI-A-1")
    // 1920 / 3840 = 0.50 -> centered 0.25..0.75
    #expect(abs((s + e) / 2.0 - 0.5) < 0.01)
    #expect(abs((e - s) - 0.5) < 0.01)
}

@Test func peerTileRectPositionsFlushWithConfiguredEdge() {
    let rule = SeamRuleInfo(
        monitor: ultrawide.id, monitorName: ultrawide.name, edge: .bottom, start: 0.25, end: 0.75,
        peer: "linux-box", peerMonitor: "HDMI-A-1", peerEdge: .top
    )
    let rect = ArrangementLayout.peerTileRect(for: rule, localDisplays: [ultrawide, portrait], peers: [linuxPeer])
    #expect(rect.y == ultrawide.height)
    #expect(abs(rect.midX - ultrawide.width / 2.0) < 1.0)
    #expect(rect.width == 1920 && rect.height == 1080)
}

@Test func validationCatchesOverlapsAllowsTouchingSplitsAndWarnsOnDisconnected() {
    let displays = [ultrawide, portrait]
    let peer2 = PeerInfo(name: "dev-rig", addr: "192.0.2.11:7461", connected: true)
    let left = SeamRuleInfo(monitor: ultrawide.id, edge: .bottom, start: 0.0, end: 0.5, peer: "linux-box", peerEdge: .top)
    let right = SeamRuleInfo(monitor: ultrawide.id, edge: .bottom, start: 0.5, end: 1.0, peer: "dev-rig", peerEdge: .top)

    // Touching split is valid with no errors.
    let ok = ArrangementLayout.validate(rules: [left, right], localDisplays: displays, peers: [linuxPeer, peer2])
    #expect(ok.isValid)

    // Overlapping source segment is rejected.
    var badSrc = right
    badSrc.start = 0.4
    let srcErr = ArrangementLayout.validate(rules: [left, badSrc], localDisplays: displays, peers: [linuxPeer, peer2])
    #expect(!srcErr.isValid)
    #expect(srcErr.errors.contains(where: { $0.contains("overlaps") }))

    // Overlapping return segment on same peer is rejected.
    var badRet = right
    badRet.peer = "linux-box"
    let retErr = ArrangementLayout.validate(rules: [left, badRet], localDisplays: displays, peers: [linuxPeer, peer2])
    #expect(!retErr.isValid)
    #expect(retErr.errors.contains(where: { $0.contains("return edge overlaps") }))

    // Disconnected monitor yields a warning, not a blocking error.
    let disconnected = SeamRuleInfo(monitor: "cg:dead:beef:00000001", monitorName: "Old Display", edge: .bottom, start: 0.25, end: 0.75, peer: "linux-box")
    let warn = ArrangementLayout.validate(rules: [disconnected], localDisplays: displays, peers: [linuxPeer])
    #expect(warn.isValid)
    #expect(warn.warnings.contains(where: { $0.contains("disconnected") }))

    // Alias "main" overlapping concrete primary display ID is rejected.
    let concrete = SeamRuleInfo(monitor: ultrawide.id, edge: .bottom, start: 0.2, end: 0.8, peer: "linux-box", peerEdge: .top)
    let alias = SeamRuleInfo(monitor: "main", edge: .bottom, start: 0.3, end: 0.7, peer: "dev-rig", peerEdge: .top)
    let aliasErr = ArrangementLayout.validate(rules: [concrete, alias], localDisplays: displays, peers: [linuxPeer, peer2])
    #expect(!aliasErr.isValid)

    // Synthetic "default" monitor ID from older sinks is recognized and not treated as disconnected.
    #expect(ArrangementLayout.isSyntheticMonitorId("default"))
    #expect(ArrangementLayout.canonicalRemoteMonitor("default") == nil)
}

@Test func makeProjectionUsesIndependentXYWorldPadding() {
    // Wide layout (spanX = 5280, spanY = 1600): independent X/Y padding avoids
    // wasting huge vertical space derived from spanX.
    let wideRects = [
        DisplayRect(x: 0, y: 0, width: 3840, height: 1600),
        DisplayRect(x: 3840, y: 0, width: 1440, height: 1600),
    ]
    let proj = ArrangementLayout.makeProjection(rects: wideRects, viewportWidth: 600, viewportHeight: 230)
    let expectedPadX = max(5280.0 * 0.08, 120.0)
    let expectedPadY = max(1600.0 * 0.10, 120.0)
    #expect(abs(proj.worldBounds.x - (-expectedPadX)) < 1e-6)
    #expect(abs(proj.worldBounds.y - (-expectedPadY)) < 1e-6)
    #expect(abs(proj.worldBounds.width - (5280.0 + expectedPadX * 2.0)) < 1e-6)
    #expect(abs(proj.worldBounds.height - (1600.0 + expectedPadY * 2.0)) < 1e-6)
    #expect(expectedPadX > expectedPadY)

    // Compare against isotropic 14% padding: scale must be significantly larger.
    let isotropicPad = max(5280.0, 1600.0) * 0.14
    let isotropicScale = min((600.0 - 32.0) / (5280.0 + isotropicPad * 2.0), (230.0 - 32.0) / (1600.0 + isotropicPad * 2.0))
    #expect(proj.scale > isotropicScale * 1.25)

    // Aspect ratio is preserved uniformly.
    let projected = proj.toView(wideRects[0])
    #expect(abs((projected.width / projected.height) - (3840.0 / 1600.0)) < 1e-6)
}

@Test func exposedIntervalsDetectsPartialBlockageOnNeighborEdge() {
    let displays = [ultrawide, portrait]

    // Ultrawide right edge (height 1600) is completely covered by portrait (height 2560).
    #expect(ArrangementLayout.exposedIntervals(for: ultrawide, edge: .right, in: displays).isEmpty)

    // Portrait left edge (height 2560) is covered on [0, 1600/2560 = 0.625], leaving [0.625, 1.0].
    let portraitLeft = ArrangementLayout.exposedIntervals(for: portrait, edge: .left, in: displays)
    #expect(portraitLeft.count == 1)
    #expect(abs(portraitLeft[0].lowerBound - 0.625) < 1e-6)
    #expect(abs(portraitLeft[0].upperBound - 1.0) < 1e-6)

    // A segment [0.4, 0.9] has midpoint 0.65 (exposed!), yet still overlaps the blocked [0, 0.625] zone.
    #expect(ArrangementLayout.edgeBlockedByLocalNeighbor(monitor: portrait, edge: .left, start: 0.4, end: 0.9, in: displays))
    // A segment [0.63, 1.0] lies entirely within the exposed lower portion.
    #expect(!ArrangementLayout.edgeBlockedByLocalNeighbor(monitor: portrait, edge: .left, start: 0.63, end: 1.0, in: displays))

    // A neighbor centered underneath splits the bottom edge into two exposed intervals.
    let lowerCenter = MonitorInfo(id: "cg:1111:4444:aaaa0003", name: "Lower", x: 960, y: 1600, width: 1920, height: 1080)
    let splitBottom = ArrangementLayout.exposedIntervals(for: ultrawide, edge: .bottom, in: [ultrawide, lowerCenter])
    #expect(splitBottom.count == 2)
    #expect(abs(splitBottom[0].lowerBound - 0.0) < 1e-6 && abs(splitBottom[0].upperBound - 0.25) < 1e-6)
    #expect(abs(splitBottom[1].lowerBound - 0.75) < 1e-6 && abs(splitBottom[1].upperBound - 1.0) < 1e-6)

    // Snapping near the exposed lower-left zone of portrait lands inside [0.63, 1.0] (never blocked).
    let nearLowerLeft = DisplayRect(x: 1920, y: 1700, width: 1920, height: 800)
    let snap = ArrangementLayout.snapPeerTile(dragged: nearLowerLeft, localDisplays: displays)
    #expect(snap != nil)
    if let snap {
        #expect(snap.monitorId == portrait.id && snap.edge == .left)
        #expect(snap.start >= 0.63 && snap.end <= 1.0)
        #expect(!ArrangementLayout.edgeBlockedByLocalNeighbor(
            monitor: portrait, edge: snap.edge, start: snap.start, end: snap.end, in: displays
        ))
    }
}

@Test func snappingOnNarrowExposedIntervalFallsBackToUnroundedBounds() throws {
    // Base display bottom edge is blocked on [0.0, 0.301] and [0.329, 1.0],
    // leaving a 0.301...0.329 exposed interval (width 0.028 >= minSpan 0.02),
    // whose 1%-rounded inward bounds (0.31...0.32 = 0.01) would be narrower than minSpan.
    let base = MonitorInfo(id: "cg:narrow:base", name: "Base", x: 0, y: 0, width: 1000, height: 1000, primary: true)
    let leftBlocker = MonitorInfo(id: "cg:narrow:left", name: "Left", x: 0, y: 1000, width: 301, height: 1000)
    let rightBlocker = MonitorInfo(id: "cg:narrow:right", name: "Right", x: 329, y: 1000, width: 671, height: 1000)
    let displays = [base, leftBlocker, rightBlocker]

    let exposed = ArrangementLayout.exposedIntervals(for: base, edge: .bottom, in: displays)
    #expect(exposed.count == 1)
    #expect(abs(exposed[0].lowerBound - 0.301) < 1e-6)
    #expect(abs(exposed[0].upperBound - 0.329) < 1e-6)

    // Dragged directly beneath the narrow exposed gap (midX = 315, y = 1005).
    let dragged = DisplayRect(x: 265, y: 1005, width: 100, height: 100)
    let snap = try #require(
        ArrangementLayout.snapPeerTile(dragged: dragged, localDisplays: displays, maxWorldDistance: 25)
    )
    #expect(snap.monitorId == base.id)
    #expect(snap.edge == .bottom)
    #expect(snap.start >= 0.301 - 1e-6 && snap.end <= 0.329 + 1e-6)
    #expect(snap.end - snap.start >= ArrangementLayout.minSpan)
    #expect(!ArrangementLayout.edgeBlockedByLocalNeighbor(
        monitor: base, edge: .bottom, start: snap.start, end: snap.end, in: displays
    ))
}

@Test func snappingRespectsDistanceCutoff() {
    let displays = [ultrawide, portrait]
    // Dropped far below all monitors (distance >> max(1920, 1080) * 1.1 = 2112).
    let farAway = DisplayRect(x: 960, y: 6000, width: 1920, height: 1080)
    #expect(ArrangementLayout.snapPeerTile(dragged: farAway, localDisplays: displays) == nil)

    // Respects explicit tighter caller-provided cutoff.
    let nearby = DisplayRect(x: 960, y: 1900, width: 1920, height: 1080) // 300pt below bottom edge
    #expect(ArrangementLayout.snapPeerTile(dragged: nearby, localDisplays: displays, maxWorldDistance: 200) == nil)
    #expect(ArrangementLayout.snapPeerTile(dragged: nearby, localDisplays: displays, maxWorldDistance: 400) != nil)
}

@Test func snappingPreservesCustomReturnEdgeAndFlipsDefaultOpposite() throws {
    let displays = [ultrawide]
    // Drag to right edge of Ultrawide (x = 3840).
    let nearRight = DisplayRect(x: 3860, y: 260, width: 1920, height: 1080)

    // Default opposite: bottom -> top, dragged to right -> flips to left.
    let defaultRule = SeamRuleInfo(monitor: ultrawide.id, edge: .bottom, peer: "linux-box", peerEdge: .top)
    let flippedSnap = try #require(ArrangementLayout.snapPeerTile(dragged: nearRight, localDisplays: displays, existingRule: defaultRule))
    #expect(flippedSnap.edge == .right)
    #expect(flippedSnap.peerEdge == .left)

    // Custom return edge: bottom -> right (not .top), dragged to right -> keeps .right.
    let customRule = SeamRuleInfo(monitor: ultrawide.id, edge: .bottom, peer: "linux-box", peerEdge: .right)
    let keptSnap = try #require(ArrangementLayout.snapPeerTile(dragged: nearRight, localDisplays: displays, existingRule: customRule))
    #expect(keptSnap.edge == .right)
    #expect(keptSnap.peerEdge == .right)
}

@Test func ghostPreviewMatchesSavedPeerTileForOffCenterReturnSpan() throws {
    let displays = [ultrawide]
    let rule = SeamRuleInfo(
        monitor: ultrawide.id, monitorName: ultrawide.name,
        edge: .bottom, start: 0.25, end: 0.75,
        peer: "linux-box", peerMonitor: "HDMI-A-1",
        peerEdge: .top, peerStart: 0.0, peerEnd: 0.4
    )
    let initial = ArrangementLayout.peerTileRect(for: rule, localDisplays: displays, peers: [linuxPeer])
    // Drag horizontally to the right by 300pt along the bottom edge.
    let dragged = DisplayRect(x: initial.x + 300, y: initial.y + 20, width: initial.width, height: initial.height)
    let snap = try #require(ArrangementLayout.snapPeerTile(dragged: dragged, localDisplays: displays, existingRule: rule))

    var saved = rule
    saved.monitor = snap.monitorId
    saved.monitorName = snap.monitorName
    saved.edge = snap.edge
    saved.start = snap.start
    saved.end = snap.end
    saved.peerEdge = snap.peerEdge

    let savedRect = ArrangementLayout.peerTileRect(for: saved, localDisplays: displays, peers: [linuxPeer])
    #expect(abs(snap.tileRect.x - savedRect.x) < 1e-6)
    #expect(abs(snap.tileRect.y - savedRect.y) < 1e-6)
    #expect(abs(snap.tileRect.width - savedRect.width) < 1e-6)
    #expect(abs(snap.tileRect.height - savedRect.height) < 1e-6)
}

@Test func remoteMainSelectorResolvesToPrimaryMonitorConsistently() throws {
    let secondaryRemote = MonitorInfo(id: "DP-1", name: "Side 24\"", x: 0, y: 0, width: 1280, height: 720, primary: false)
    let primaryRemote = MonitorInfo(id: "HDMI-A-1", name: "Primary 27\"", x: 1280, y: 0, width: 2560, height: 1440, primary: true)
    let dualPeer = PeerInfo(
        name: "dev-rig", addr: "192.0.2.11:7461", edge: "right", connected: true,
        monitors: [secondaryRemote, primaryRemote]
    )

    // Case-insensitive "main" / "primary" resolve to the primary remote monitor.
    #expect(ArrangementLayout.resolveRemoteMonitor("main", in: dualPeer)?.id == "HDMI-A-1")
    #expect(ArrangementLayout.resolveRemoteMonitor("MAIN", in: dualPeer)?.id == "HDMI-A-1")
    #expect(ArrangementLayout.resolveRemoteMonitor("primary", in: dualPeer)?.id == "HDMI-A-1")
    #expect(ArrangementLayout.isRemoteMonitorOnline("MAIN", in: dualPeer))

    // Sizing uses the primary monitor's exact dimensions rather than the combined bounding box.
    let size = ArrangementLayout.peerSurfaceSize(peer: dualPeer, monitorId: "MAIN")
    #expect(size.width == 2560 && size.height == 1440)

    // Validation treats "main" as online (no disconnected warning).
    let mainRule = SeamRuleInfo(
        monitor: ultrawide.id, edge: .bottom, start: 0.25, end: 0.75,
        peer: "dev-rig", peerMonitor: "main", peerEdge: .top
    )
    let valid = ArrangementLayout.validate(rules: [mainRule], localDisplays: [ultrawide], peers: [dualPeer])
    #expect(valid.isValid)
    #expect(valid.warnings.isEmpty)

    // Return-edge overlap between "main" and concrete primary ID "HDMI-A-1" is caught.
    let concreteRule = SeamRuleInfo(
        monitor: ultrawide.id, edge: .top, start: 0.25, end: 0.75,
        peer: "dev-rig", peerMonitor: "HDMI-A-1", peerEdge: .top, peerStart: 0.4, peerEnd: 0.9
    )
    let overlap = ArrangementLayout.validate(rules: [mainRule, concreteRule], localDisplays: [ultrawide], peers: [dualPeer])
    #expect(!overlap.isValid)
    #expect(overlap.errors.contains(where: { $0.contains("return edge overlaps") }))
}

@Test func fractionalEndpointClampingRoundsInwardWithoutMutatingOtherEnd() {
    // end = 0.257: hard limit is 0.237; must round inward to 0.23 (leaving 0.027 >= 0.02), never 0.24.
    let clampedStart = ArrangementLayout.clampStart(0.30, end: 0.257)
    #expect(clampedStart == 0.23)
    #expect(0.257 - clampedStart >= ArrangementLayout.minSpan)

    // Exact decimal limit: end = 0.30 -> 0.30 - 0.02 = 0.28 (must not under-shoot to 0.27 from float drift).
    #expect(ArrangementLayout.clampStart(0.50, end: 0.30) == 0.28)
    #expect(ArrangementLayout.clampStart(-0.2, end: 0.50) == 0.0)
    #expect(ArrangementLayout.clampStart(0.10, end: 0.50) == 0.10)

    // start = 0.243: hard limit is 0.263; must round inward (upward) to 0.27 (leaving 0.027 >= 0.02), never 0.26.
    let clampedEnd = ArrangementLayout.clampEnd(0.20, start: 0.243)
    #expect(clampedEnd == 0.27)
    #expect(clampedEnd - 0.243 >= ArrangementLayout.minSpan)

    // Exact decimal limit: start = 0.28 -> 0.28 + 0.02 = 0.30 (must not over-shoot to 0.31 from float drift).
    #expect(ArrangementLayout.clampEnd(0.10, start: 0.28) == 0.30)
    #expect(ArrangementLayout.clampEnd(1.4, start: 0.50) == 1.0)
    #expect(ArrangementLayout.clampEnd(0.80, start: 0.50) == 0.80)
}

@Test func effectivePreviewRulesFallsBackPerPeerWhenOnlyOnePeerHasExplicitSeams() {
    let devRig = PeerInfo(name: "dev-rig", addr: "192.0.2.11:7461", edge: "left", connected: true)
    let explicitLinux = SeamRuleInfo(monitor: ultrawide.id, edge: .bottom, start: 0.25, end: 0.75, peer: "linux-box", peerEdge: .top)

    let preview = ArrangementLayout.effectivePreviewRules(
        explicitSeams: [explicitLinux],
        peers: [linuxPeer, devRig],
        localDisplays: [ultrawide, portrait]
    )
    #expect(preview.count == 2)
    #expect(preview[0] == explicitLinux)
    #expect(preview[1].peer == "dev-rig")
    #expect(preview[1].edge == .left)
    #expect(preview[1].start == 0.0 && preview[1].end == 1.0)
}

@Test func formatRemoteMonitorLabelOmitsDuplicateIdAndName() {
    let same = MonitorInfo(id: "HDMI-A-1", name: "HDMI-A-1", x: 0, y: 0, width: 1920, height: 1080)
    #expect(ArrangementLayout.formatRemoteMonitorLabel(same) == "HDMI-A-1 (1920 \u{00D7} 1080)")

    let caseInsensitive = MonitorInfo(id: "hdmi-a-1", name: "HDMI-A-1", x: 0, y: 0, width: 1920, height: 1080)
    #expect(ArrangementLayout.formatRemoteMonitorLabel(caseInsensitive) == "hdmi-a-1 (1920 \u{00D7} 1080)")

    let distinct = MonitorInfo(id: "DP-1", name: "Studio Display", x: 0, y: 0, width: 5120, height: 2880)
    #expect(ArrangementLayout.formatRemoteMonitorLabel(distinct) == "DP-1 \u{2014} Studio Display (5120 \u{00D7} 2880)")
}

@Test func setSeamsCommandSendsExpectedJSONOverControlClient() async throws {
    let d = FakeDaemon()
    defer { d.closeAll() }
    let client = ControlClient(socketPath: d.path)
    let runner = Task { await client.run() }
    defer { runner.cancel() }
    var it = client.events.makeAsyncIterator()
    let fd = await d.accept()
    await d.handshake(fd)
    _ = await it.next()

    let rule = SeamRuleInfo(
        monitor: ultrawide.id, monitorName: ultrawide.name, edge: .bottom, start: 0.25, end: 0.75,
        peer: "linux-box", peerMonitor: "HDMI-A-1", peerMonitorName: "Portable 15\"", peerEdge: .top
    )
    async let reply: JSONValue = client.request("set_seams", SeamRuleInfo.setSeamsParams([rule]))
    let obj = await d.readObject(fd)
    #expect(obj["cmd"] == .string("set_seams"))
    guard case .array(let arr) = obj["seams"], arr.count == 1 else {
        Issue.record("expected seams array"); return
    }
    #expect(arr[0]["edge"] == .string("bottom"))
    #expect(arr[0]["peer_edge"] == .string("top"))
    #expect(arr[0]["start"] == .number(0.25))
    #expect(arr[0]["end"] == .number(0.75))
    let id: Int = if case .number(let n) = obj["id"] { Int(n) } else { 0 }
    d.send(fd, #"{"id":\#(id),"ok":true,"data":{"seams":[],"restart_required":false}}"# + "\n")
    let res = try await reply
    #expect(res["restart_required"] == .bool(false))
}
