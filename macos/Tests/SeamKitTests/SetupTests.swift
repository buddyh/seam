import Foundation
import Testing
@testable import SeamKit

/// Stands in for TCC: no test ever raises a real permission prompt.
@MainActor
private final class FakePermissions: PermissionProvider {
    var accessibilityGranted = false
    var microphone: MicPermission = .notDetermined
    /// What the "prompt" answers.
    var answer: MicPermission = .granted
    var requests = 0
    var openedAccessibility = 0
    var openedMicrophone = 0

    func requestMicrophone() async -> MicPermission {
        requests += 1
        microphone = answer
        return answer
    }

    func openAccessibilitySettings() { openedAccessibility += 1 }
    func openMicrophoneSettings() { openedMicrophone += 1 }
}

private struct Refused: LocalizedError {
    var errorDescription: String? { "refused" }
}

@MainActor
private final class FakeBackend: SetupBackend {
    var edges: [(String, String)] = []
    var mic: [Bool] = []
    var onMicChange: (() -> Void)?
    var restartRequired = true
    var fail = false

    func saveEdge(peer: String, edge: String) async throws -> Bool {
        if fail { throw Refused() }
        edges.append((peer, edge))
        return restartRequired
    }

    func setMicFeature(_ enabled: Bool) async throws {
        if fail { throw Refused() }
        mic.append(enabled)
        onMicChange?()
    }
}

@MainActor
private func rig() -> (SetupFlow, FakePermissions, FakeBackend) {
    let perms = FakePermissions()
    let backend = FakeBackend()
    return (SetupFlow(permissions: perms, backend: backend), perms, backend)
}

@MainActor @Test func opensAtLaunchOnlyWithoutPeersOrMarker() {
    #expect(SetupFlow.shouldOpenAtLaunch(peerCount: 0, onboarded: false))
    #expect(!SetupFlow.shouldOpenAtLaunch(peerCount: 0, onboarded: true))
    #expect(!SetupFlow.shouldOpenAtLaunch(peerCount: 1, onboarded: false))
}

@MainActor @Test func accessibilityGatesContinueUntilGranted() async {
    let (flow, perms, _) = rig()
    #expect(flow.step == .welcome && flow.canContinue && !flow.canSkip && !flow.canGoBack)
    await flow.next()
    #expect(flow.step == .accessibility)
    #expect(!flow.canContinue && flow.canSkip)
    await flow.next()  // refused: not granted
    #expect(flow.step == .accessibility)

    flow.openAccessibilitySettings()
    #expect(perms.openedAccessibility == 1)
    perms.accessibilityGranted = true  // the person flips the switch
    flow.refreshPermissions()
    #expect(flow.canContinue && !flow.canSkip)  // nothing left to skip
    await flow.next()
    #expect(flow.step == .microphone)
    #expect(!flow.skipped.contains(.accessibility))
}

@MainActor @Test func pollingPicksUpTheGrantAndStopsWhenTheStepChanges() async {
    let (flow, perms, _) = rig()
    await flow.next()
    let poller = Task { await flow.pollAccessibility(every: .milliseconds(10)) }
    try? await Task.sleep(for: .milliseconds(50))
    #expect(!flow.accessibility)
    perms.accessibilityGranted = true
    try? await Task.sleep(for: .milliseconds(50))
    #expect(flow.accessibility)
    await flow.next()
    // Off the step, the loop ends by itself.
    await poller.value
    #expect(flow.step == .microphone)
}

@MainActor @Test func skippingAccessibilityIsRecorded() async {
    let (flow, _, _) = rig()
    await flow.next()
    flow.skip()
    #expect(flow.step == .microphone)
    #expect(flow.skipped == [.accessibility])
    flow.back()
    #expect(flow.step == .accessibility)
}

@MainActor @Test func microphoneIsNeverRequestedUnlessWanted() async {
    let (flow, perms, backend) = rig()
    await flow.next(); flow.skip()
    #expect(flow.step == .microphone)
    #expect(!flow.wantsMic && flow.canContinue && !flow.canSkip)
    await flow.requestMicrophone()  // not wanted: does nothing
    await flow.next()
    #expect(flow.step == .pairing)
    #expect(perms.requests == 0 && perms.openedMicrophone == 0)
    #expect(backend.mic.isEmpty)  // the feature is left alone
}

@MainActor @Test func wantedMicrophoneNeedsTheGrantThenTurnsTheFeatureOn() async {
    let (flow, perms, backend) = rig()
    await flow.next(); flow.skip()
    flow.wantsMic = true
    #expect(!flow.canContinue && flow.canSkip)
    await flow.requestMicrophone()
    #expect(perms.requests == 1)
    #expect(flow.microphone == .granted && flow.canContinue && !flow.canSkip)
    await flow.requestMicrophone()  // already granted: no second prompt
    #expect(perms.requests == 1)
    await flow.next()
    #expect(backend.mic == [true])
    #expect(flow.micEnabled && flow.step == .pairing)
}

@MainActor @Test func goingBackCanActuallyTurnTheMicrophoneOff() async {
    let (flow, perms, backend) = rig()
    perms.microphone = .granted
    flow.refreshPermissions()
    await flow.next(); flow.skip()
    flow.wantsMic = true
    await flow.next()
    flow.back()
    flow.wantsMic = false
    flow.setMicStatus(true)
    #expect(!flow.wantsMic && flow.micEnabled)
    backend.fail = true
    await flow.next()
    #expect(flow.step == .microphone && flow.micEnabled && !flow.wantsMic)
    backend.fail = false
    await flow.next()
    #expect(flow.step == .pairing && !flow.micEnabled)
    #expect(backend.mic == [true, false])
}

@MainActor @Test func aNewerMicStatusWinsWhileTheSetupRequestIsPending() async {
    let (flow, _, backend) = rig()
    flow.setMicStatus(true)
    await flow.next(); flow.skip()
    flow.wantsMic = false
    backend.onMicChange = { [weak flow] in flow?.setMicStatus(true) }
    await flow.next()
    #expect(flow.step == .microphone && flow.wantsMic && flow.micEnabled && flow.error != nil)
    backend.onMicChange = { [weak flow] in flow?.setMicStatus(false) }
    flow.wantsMic = false
    await flow.next()
    #expect(flow.step == .pairing && !flow.micEnabled && flow.error == nil)
}

@MainActor @Test func existingMicSettingIsShownWithoutWritingItOrAskingForPermission() async {
    let (flow, perms, backend) = rig()
    flow.restart(micEnabled: true)
    await flow.next(); flow.skip()
    #expect(flow.wantsMic && flow.canSkip)
    flow.setMicStatus(false)
    #expect(!flow.wantsMic && flow.canContinue)
    flow.setMicStatus(true)
    #expect(flow.wantsMic)
    flow.skip()
    #expect(backend.mic.isEmpty && perms.requests == 0 && flow.micEnabled)
    flow.back()
    flow.wantsMic = false
    await flow.next()
    #expect(backend.mic == [false] && perms.requests == 0)
}

@MainActor @Test func deniedMicrophoneOpensSettingsInsteadOfPrompting() async {
    let (flow, perms, backend) = rig()
    perms.microphone = .denied
    flow.refreshPermissions()
    await flow.next(); flow.skip()
    flow.wantsMic = true
    await flow.requestMicrophone()
    #expect(perms.requests == 0 && perms.openedMicrophone == 1)
    #expect(!flow.canContinue)
    flow.skip()
    #expect(flow.step == .pairing && flow.skipped.contains(.microphone))
    #expect(backend.mic.isEmpty)
}

@MainActor @Test func micFeatureFailureStaysOnTheStep() async {
    let (flow, perms, backend) = rig()
    perms.microphone = .granted
    flow.refreshPermissions()
    await flow.next(); flow.skip()
    flow.wantsMic = true
    backend.fail = true
    await flow.next()
    #expect(flow.step == .microphone && flow.error == "refused" && !flow.micEnabled)
}

/// Runs a flow up to the pairing step.
@MainActor
private func atPairing() async -> (SetupFlow, FakePermissions, FakeBackend) {
    let r = rig()
    await r.0.next(); r.0.skip(); await r.0.next()
    #expect(r.0.step == .pairing)
    return r
}

@MainActor @Test func pairingNeedsAPeerThenTheEdgeIsSaved() async {
    let (flow, _, backend) = await atPairing()
    #expect(!flow.canContinue && flow.canSkip)
    flow.setPeers([PeerInfo(name: "linux-box", addr: "192.0.2.10:7461", edge: "right")])
    // A peer that came in from the status counts the same as one paired here.
    flow.paired(name: "linux-box")
    #expect(flow.edgeTarget == "linux-box" && flow.canContinue && !flow.canSkip)
    await flow.next()
    #expect(flow.step == .edge)
    #expect(flow.edge == "right")  // starts at the stored edge
    flow.edge = "left"
    // A status update (latency, a reconnect) does not undo the choice.
    flow.setPeers([PeerInfo(name: "linux-box", addr: "192.0.2.10:7461", edge: "right", connected: true)])
    #expect(flow.edge == "left")
    await flow.next()
    #expect(backend.edges.map { "\($0.0)=\($0.1)" } == ["linux-box=left"])
    #expect(flow.step == .done && flow.savedEdge == "left" && flow.restartRequired)
    #expect(!flow.canGoBack && !flow.canSkip)
}

@MainActor @Test func aPeerPairedBeforeItsStatusArrivesStillSeedsTheEdge() async {
    let (flow, _, _) = await atPairing()
    flow.paired(name: "mini")  // the `done` event can beat the status event
    #expect(flow.edge == "right")
    flow.setPeers([PeerInfo(name: "mini", addr: "192.0.2.3:7461", edge: "left")])
    #expect(flow.edge == "left")
}

@MainActor @Test func edgeSaveFailureStaysOnTheStep() async {
    let (flow, _, backend) = await atPairing()
    flow.paired(name: "linux-box")
    flow.setPeers([PeerInfo(name: "linux-box", addr: "one")])
    await flow.next()
    backend.fail = true
    await flow.next()
    #expect(flow.step == .edge && flow.error == "refused" && flow.savedEdge == nil)
}

@MainActor @Test func skippingPairingWithNoPeerGoesToDone() async {
    let (flow, _, backend) = await atPairing()
    flow.skip()
    #expect(flow.step == .done && flow.skipped.contains(.pairing))
    #expect(flow.completion(status: Status(name: "Mac")) == .unpaired)
    #expect(flow.completion(status: nil) == .disconnected)
    #expect(flow.edgeTarget == nil && backend.edges.isEmpty)
    let later = PeerInfo(name: "Another machine", addr: "192.0.2.2:7461", edge: "right", connected: true)
    flow.setPeers([later])
    #expect(flow.completion(status: Status(name: "Mac", peers: [later])) == .unpaired)
}

@MainActor @Test func deferringAnIncomingPairingDoesNotTrustANewPeerWithTheSameName() async {
    let (flow, _, _) = await atPairing()
    flow.paired(name: "Studio", fingerprint: "AA")
    let other = PeerInfo(name: "Studio", fingerprint: "bb", addr: "192.0.2.4:7461", edge: "right", connected: true)
    flow.setPeers([other])
    #expect(!flow.canContinue && flow.pairedMachine == nil)
    flow.setPeers([])
    flow.skip()
    #expect(flow.skipped.contains(.edge) && !flow.skipped.contains(.pairing))
    let actual = PeerInfo(name: "Studio", fingerprint: "aa")
    flow.setPeers([actual])
    #expect(flow.completion(status: Status(name: "Mac", peers: [actual])) == .missingAddress)
    flow.setPeers([other])
    #expect(flow.completion(status: Status(name: "Mac", peers: [other])) == .unpaired)
}

@MainActor @Test func readinessRequiresALiveRouteToTheSameMachine() async {
    let (flow, _, _) = await atPairing()
    let peer = PeerInfo(name: "Desk", fingerprint: "one", addr: "192.0.2.1:7461", edge: "left")
    var status = Status(name: "Mac", peers: [peer])
    flow.setPeers(status.peers)
    await flow.next()
    await flow.next()
    #expect(flow.completion(status: status) == .offline)
    status.peers[0].connected = true
    status.input = false
    #expect(flow.completion(status: status) == .inputOff)
    status.input = true
    status.secureInput.active = true
    #expect(flow.completion(status: status) == .paused)
    status.secureInput.active = false
    #expect(flow.completion(status: status) == .checkDisplays)
    status.displays = [MonitorInfo(id: "internal", name: "Mac", x: 0, y: 0, width: 1600, height: 1000, primary: true)]
    #expect(flow.completion(status: status) == .ready)
    status.seams = [SeamRuleInfo(monitor: "main", edge: .right, peer: "Desk")]
    #expect(flow.completion(status: status) == .checkDisplays)
    status.seams[0].active = true
    #expect(flow.completion(status: status) == .customEdge)
    status.seams[0].edge = .left
    #expect(flow.completion(status: status) == .ready)
    status.displays.append(MonitorInfo(id: "aux", name: "Desk", x: -800, y: 0, width: 800, height: 1000))
    #expect(flow.completion(status: status) == .checkDisplays)
    status.displays[1].height = 450
    status.seams[0].end = 0.45
    #expect(flow.completion(status: status) == .checkDisplays)
    status.seams[0].end = 0.9
    #expect(flow.completion(status: status) == .ready)
    status.seams[0].active = false
    status.seams[0].status = .targetDisconnected
    #expect(flow.completion(status: status) == .missingDestination)
    status.seams[0].status = .sourceDisconnected
    #expect(flow.completion(status: status) == .checkDisplays)
    status.seamsDecodeError = "Unreadable rules"
    #expect(flow.completion(status: status) == .unreadableRules)
    status.peers[0].fingerprint = "different"
    #expect(flow.completion(status: status) == .unpaired)
}

@MainActor @Test func setupUsesTheSelectedPeerAlongsideOtherConnections() async {
    let (flow, _, _) = await atPairing()
    let a = PeerInfo(name: "Studio", addr: "192.0.2.1:7461")
    let b = PeerInfo(name: "Laptop", addr: "192.0.2.2:7461")
    var status = Status(name: "Mac", peers: [PeerInfo(name: "Incoming"), a, b])
    flow.setPeers(status.peers)
    flow.paired(name: b.name)
    await flow.next(); await flow.next()
    #expect(flow.completion(status: status) == .checkDisplays)
    status.seams = [
        SeamRuleInfo(monitor: "main", edge: .left, peer: "Incoming"),
        SeamRuleInfo(monitor: "main", edge: .top, peer: b.name)
    ]
    #expect(flow.completion(status: status) == .offline)
    status.peers = [b, a]
    status.seams.insert(SeamRuleInfo(monitor: "main", edge: .right, peer: a.name), at: 0)
    #expect(flow.completion(status: status) == .offline)
    // A connected incoming Mac needs no second dial address.
    status.peers[0].addr = nil
    status.seams = []
    status.displays = [MonitorInfo(id: "main", name: "Main", x: 0, y: 0, width: 800, height: 600)]
    status.peers[0].connected = true
    status.peers[1].connected = true
    status.peers[0].edge = "right"
    #expect(flow.completion(status: status) == .ready)
    status.peers[0].acceptsInput = false
    #expect(flow.completion(status: status) == .remoteInputOff)
    status.peers[0].acceptsInput = true
    status.seams = [SeamRuleInfo(monitor: "main", edge: .right, peer: a.name)]
    status.seams[0].active = true
    #expect(flow.completion(status: status) == .checkDisplays)
    status.seams[0].end = 0.6
    #expect(flow.completion(status: status) == .ready)
    status.seams = []
    status.peers[1].edge = "right"
    status.peers.reverse()
    #expect(flow.completion(status: status) == .checkDisplays)
}

@MainActor @Test func addingOnlyAnAddressStillNeedsACrossingToSendInput() async {
    let (flow, _, _) = await atPairing()
    flow.paired(name: "Studio", fingerprint: "aa")
    flow.skip()
    var status = Status(name: "Mac", peers: [PeerInfo(name: "Studio", fingerprint: "aa", addr: "192.0.2.4:7461")])
    #expect(flow.completion(status: status) == .checkDisplays)
    status.input = false
    #expect(flow.completion(status: status) == .inputOff)
    status.input = true
    status.peers[0].edge = "left"
    #expect(flow.completion(status: status) == .offline)
}

@MainActor @Test func aRerunUsesTheExistingPeerForTheEdge() async {
    let (flow, _, backend) = await atPairing()
    // A peer without an address (one that dials this Mac) has no edge here.
    flow.setPeers([PeerInfo(name: "listener"), PeerInfo(name: "linux-box", addr: "192.0.2.2:7461", edge: "left")])
    #expect(flow.edgeTarget == "linux-box" && flow.edge == "left" && flow.canContinue)
    #expect(!flow.canSkip)  // Continue already goes on to the edge
    await flow.next()
    #expect(flow.step == .edge)
    backend.restartRequired = false
    await flow.next()
    #expect(backend.edges.map { "\($0.0)=\($0.1)" } == ["linux-box=left"])
    #expect(flow.step == .done && !flow.restartRequired)
}

@MainActor @Test func restartGoesBackToWelcomeAndClearsTheRun() async {
    let (flow, perms, _) = await atPairing()
    flow.paired(name: "linux-box")
    flow.setPeers([PeerInfo(name: "linux-box", addr: "one")])
    await flow.next(); await flow.next()
    #expect(flow.step == .done)
    perms.accessibilityGranted = true
    flow.restart()
    #expect(flow.step == .welcome && flow.pairedPeer == nil && flow.savedEdge == nil)
    #expect(flow.skipped.isEmpty && flow.accessibility)
}

@MainActor @Test func anotherSetupRunStartsWithFreshChoices() async {
    let (flow, perms, backend) = rig()
    perms.microphone = .granted
    flow.refreshPermissions()
    for _ in 0..<2 {
        await flow.next(); flow.skip()
        #expect(!flow.wantsMic && !flow.micEnabled)
        flow.wantsMic = true
        await flow.next()
        flow.skip()
        flow.edge = "left"
        flow.restart()
        #expect(flow.edge == "right")
    }
    #expect(backend.mic == [true, true])
}

@MainActor @Test func edgeChoiceStaysWithTheSelectedPeer() async {
    let (flow, _, backend) = await atPairing()
    let first = PeerInfo(name: "First", fingerprint: "a", addr: "one", edge: "left")
    let second = PeerInfo(name: "Second", fingerprint: "b", addr: "two")
    flow.setPeers([first, second])
    await flow.next()
    flow.edge = "top"
    flow.setPeers([second, first])
    #expect(flow.edgeTarget == first.name && flow.edge == "top")
    var replacement = first
    replacement.fingerprint = "c"
    flow.setPeers([second, replacement])
    await flow.next()
    #expect(flow.step == .edge && backend.edges.isEmpty)
    flow.back()
    #expect(flow.edgeTarget == second.name && flow.edge == "right")
}

@MainActor @Test func acceptedPeerWithoutAddressCanDeferEdgeSetup() async {
    let (flow, _, backend) = await atPairing()
    flow.paired(name: "Desktop")
    flow.setPeers([PeerInfo(name: "Desktop")])
    #expect(!flow.canContinue && flow.canSkip)
    flow.skip()
    #expect(flow.step == .done && flow.pairedPeer == "Desktop")
    #expect(flow.completion(status: Status(name: "Mac", peers: flow.knownPeers)) == .missingAddress)
    #expect(backend.edges.isEmpty)
    flow.restart()
    await flow.next(); flow.skip(); await flow.next()
    #expect(flow.step == .pairing && flow.canSkip && !flow.canContinue)
    flow.skip()
    #expect(flow.completionTarget == "Desktop")
    #expect(flow.completion(status: Status(name: "Mac", peers: flow.knownPeers)) == .missingAddress)
    flow.setPeers([PeerInfo(name: "New", addr: "192.0.2.3:7461"), PeerInfo(name: "Desktop", fingerprint: "new")])
    #expect(flow.completionTarget == "Desktop")
    #expect(flow.completion(status: Status(name: "Mac", peers: flow.knownPeers)) == .unpaired)
}
