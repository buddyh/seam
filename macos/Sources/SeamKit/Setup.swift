import Foundation
import Observation

/// Microphone permission, as the setup flow needs it.
public enum MicPermission: Sendable, Equatable {
    case notDetermined, granted, denied, restricted
}

/// Reads and requests the macOS permissions the setup flow asks for. The app
/// passes the real one; tests pass a fake, so they never raise a TCC prompt.
@MainActor
public protocol PermissionProvider: AnyObject {
    /// Accessibility, as `AXIsProcessTrusted` reports it. Never prompts.
    var accessibilityGranted: Bool { get }
    /// The current microphone status. Never prompts.
    var microphone: MicPermission { get }
    /// Shows the system microphone prompt (only when not yet determined).
    func requestMicrophone() async -> MicPermission
    func openAccessibilitySettings()
    func openMicrophoneSettings()
}

/// The daemon commands the setup flow needs. The app sends them over the
/// control API; tests record them.
@MainActor
public protocol SetupBackend: AnyObject {
    /// `peer_update` with only an edge. Returns `restart_required`.
    func saveEdge(peer: String, edge: String) async throws -> Bool
    /// `set_feature mic`.
    func setMicFeature(_ enabled: Bool) async throws
}

public enum SetupStep: Int, CaseIterable, Sendable, Comparable {
    case welcome, accessibility, microphone, pairing, edge, done

    public static func < (a: SetupStep, b: SetupStep) -> Bool { a.rawValue < b.rawValue }

    public var title: String {
        switch self {
        case .welcome: "Welcome"
        case .accessibility: "Accessibility"
        case .microphone: "Microphone"
        case .pairing: "Pair"
        case .edge: "Edge"
        case .done: "Done"
        }
    }
}

/// The first-run setup: welcome, Accessibility, Microphone, pairing, screen
/// edge, done. It holds only the step logic; the window draws it and drives
/// pairing through `PairController`.
///
/// - Accessibility: Continue needs the grant; until then Skip moves on
///   without it.
/// - Microphone: asked only when the person wants the mic feature. Continue
///   then needs the grant. Continue applies an explicit change, including
///   turning sharing back off. Skip leaves the feature alone and never prompts.
/// - Pairing: Continue needs a paired machine, from this run or from before.
///   Without one, Skip goes straight to Done.
/// - Edge: saved with `peer_update` on Continue.
///
/// Skip is offered only where it differs from Continue.
@MainActor @Observable
public final class SetupFlow {
    public private(set) var step: SetupStep = .welcome
    public private(set) var accessibility: Bool
    public private(set) var microphone: MicPermission
    /// Follow the daemon until the person edits the switch. Keep an unsaved
    /// choice across status refreshes, including while a permission sheet is up.
    private var micChoice: Bool?
    @ObservationIgnored private var micRevision = 0
    public var wantsMic: Bool {
        get { micChoice ?? micEnabled }
        set { micChoice = newValue }
    }
    /// The machine paired during this run.
    public private(set) var pairedPeer: String?
    private var pairedFingerprint: String?
    /// All saved peers, including incoming pairings without an address.
    public private(set) var knownPeers: [PeerInfo] = []
    /// The edge the person picks on the edge step.
    public var edge = "right"
    /// Set once the edge was saved, with what was saved.
    public private(set) var savedEdge: String?
    /// The daemon must restart for the saved edge to apply.
    public private(set) var restartRequired = false
    public private(set) var micEnabled = false
    public private(set) var skipped: Set<SetupStep> = []
    public private(set) var error: String?
    public private(set) var busy = false

    // A status refresh can reorder or replace peers while the edge page is open.
    private var edgePeer: PeerInfo?
    @ObservationIgnored private var edgeSeededFor: String?
    @ObservationIgnored private let permissions: PermissionProvider
    @ObservationIgnored private let backend: SetupBackend

    public init(permissions: PermissionProvider, backend: SetupBackend) {
        self.permissions = permissions
        self.backend = backend
        accessibility = permissions.accessibilityGranted
        microphone = permissions.microphone
    }

    /// Whether the window should open by itself at launch: nothing is paired
    /// yet and setup was never finished or closed.
    public static func shouldOpenAtLaunch(peerCount: Int, onboarded: Bool) -> Bool {
        peerCount == 0 && !onboarded
    }

    /// The peer whose edge the edge step sets: the one paired now, else the
    /// first connected or dialable one from before.
    public var edgeTarget: String? {
        edgePeer?.name ?? pairedPeer ?? knownPeers.first(where: { ($0.connected || $0.addr != nil) })?.name
    }

    /// An incoming pairing can still be repaired even if it has no route yet.
    public var completionTarget: String? {
        if step == .done && skipped.contains(.pairing) { return nil }
        return edgeTarget ?? knownPeers.first?.name
    }

    /// Pair completion can arrive before the first status for this identity.
    public var pairedMachine: PeerInfo? {
        knownPeers.first { $0.name == pairedPeer && matchesPairing($0) }
    }

    private func matchesPairing(_ peer: PeerInfo) -> Bool {
        guard let pairedFingerprint else { return true }
        return peer.fingerprint.lowercased() == pairedFingerprint
    }

    /// The steps this run shows, for the progress row.
    public var steps: [SetupStep] { SetupStep.allCases }

    /// Pairing can finish before a usable crossing exists.
    public enum Completion: Equatable, Sendable {
        case disconnected, unpaired, missingAddress, offline, inputOff, paused, checkDisplays, ready
        case remoteInputOff, customEdge, unreadableRules, missingDestination
    }

    /// Re-evaluate while the helper or a display is reconnecting.
    public func completion(status: Status?) -> Completion {
        guard let status else { return .disconnected }
        guard let name = completionTarget,
              let peer = status.peers.first(where: { $0.name == name }), matchesPairing(peer),
              edgePeer == nil || peer.fingerprint == edgePeer?.fingerprint else { return .unpaired }
        guard peer.connected || peer.addr != nil else { return .missingAddress }
        guard status.seamsDecodeError == nil else { return .unreadableRules }
        guard status.input else { return .inputOff }
        let zones = status.seams.filter { $0.peer == name }
        guard !zones.isEmpty || peer.edge != nil else { return .checkDisplays }
        guard peer.connected else { return .offline }
        guard peer.acceptsInput != false else { return .remoteInputOff }
        if zones.isEmpty, status.peers.prefix(while: { $0.name != name }).contains(where: { other in
            other.connected && other.acceptsInput != false && other.edge == peer.edge
                && !status.seams.contains(where: { $0.peer == other.name })
        }) { return .checkDisplays }
        guard !status.secureInput.active else { return .paused }
        return crossing(for: peer, zones: zones, status: status)
    }

    private func crossing(for peer: PeerInfo, zones: [SeamRuleInfo], status: Status) -> Completion {
        let displays = status.displays
        if zones.isEmpty {
            guard let edge = peer.edge.flatMap(SeamEdge.init(rawValue:)),
                  savedEdge == nil || edge.rawValue == savedEdge else { return .checkDisplays }
            let usable = displays.contains { display in
                // Active explicit zones win before any legacy edge.
                let reserved = status.seams.filter {
                    $0.active && $0.edge == edge
                        && ArrangementLayout.resolveLocalMonitor($0.monitor, in: displays)?.id == display.id
                }.map { ($0.start, $0.end) }
                return !ArrangementLayout.exposedIntervals(
                    for: display, edge: edge, in: displays, reserved: reserved
                ).isEmpty
            }
            return usable ? .ready : .checkDisplays
        }
        // A monitor can be online with part or all of this edge behind another display.
        let usable = zones.filter { zone in
            guard zone.active,
                  let monitor = ArrangementLayout.resolveLocalMonitor(zone.monitor, in: displays) else { return false }
            let exposed = ArrangementLayout.exposedIntervals(for: monitor, edge: zone.edge, in: displays)
            return exposed.contains { max($0.lowerBound, zone.start) < min($0.upperBound, zone.end) }
        }
        if usable.isEmpty {
            return zones.contains { $0.status == .targetDisconnected } ? .missingDestination : .checkDisplays
        }
        if let savedEdge, !usable.contains(where: { $0.edge.rawValue == savedEdge }) { return .customEdge }
        return .ready
    }

    // MARK: inputs

    public func setMicStatus(_ enabled: Bool) {
        micRevision += 1
        micEnabled = enabled
    }

    public func refreshPermissions() {
        accessibility = permissions.accessibilityGranted
        microphone = permissions.microphone
    }

    /// Polls Accessibility once a second while the flow is on that step, so
    /// the grant shows up as soon as the person flips the switch.
    public func pollAccessibility(every interval: Duration = .seconds(1)) async {
        while !Task.isCancelled && step == .accessibility {
            refreshPermissions()
            try? await Task.sleep(for: interval)
        }
    }

    public func setPeers(_ peers: [PeerInfo]) {
        knownPeers = peers
        if pairedFingerprint == nil, let peer = pairedMachine, !peer.fingerprint.isEmpty {
            pairedFingerprint = peer.fingerprint.lowercased()
        }
        seedEdge()
    }

    /// A pairing in this window finished.
    public func paired(name: String, fingerprint: String = "") {
        pairedPeer = name
        pairedFingerprint = fingerprint.isEmpty ? nil : fingerprint.lowercased()
        edgePeer = nil
        edgeSeededFor = nil
        skipped.remove(.pairing)
        seedEdge()
    }

    /// Starts the edge picker at the target's stored edge, once per target,
    /// so a later status update never undoes the person's choice.
    private func seedEdge() {
        guard let target = edgeTarget, target != edgeSeededFor,
              let peer = knownPeers.first(where: { $0.name == target && matchesPairing($0) }) else { return }
        edgeSeededFor = target
        edge = peer.edge ?? "right"
    }

    // MARK: navigation

    public var canContinue: Bool {
        guard !busy else { return false }
        switch step {
        case .welcome, .done: return true
        case .accessibility: return accessibility
        case .microphone: return !wantsMic || microphone == .granted
        case .pairing:
            guard let target = edgeTarget else { return false }
            return knownPeers.contains { $0.name == target && matchesPairing($0) && ($0.connected || $0.addr != nil) }
        case .edge:
            guard let edgePeer else { return false }
            return knownPeers.contains {
                $0.name == edgePeer.name && $0.fingerprint == edgePeer.fingerprint && ($0.connected || $0.addr != nil)
            }
        }
    }

    public var canSkip: Bool {
        guard !busy else { return false }
        switch step {
        case .accessibility: return !accessibility
        case .microphone: return wantsMic && microphone != .granted
        case .pairing: return !canContinue
        default: return false
        }
    }

    public var canGoBack: Bool { step != .welcome && step != .done && !busy }

    public func next() async {
        guard canContinue else { return }
        error = nil
        switch step {
        case .welcome:
            step = .accessibility
        case .accessibility:
            skipped.remove(.accessibility)
            step = .microphone
        case .microphone:
            skipped.remove(.microphone)
            if let choice = micChoice, choice != micEnabled {
                let revision = micRevision
                guard await run({ try await self.backend.setMicFeature(choice) }) else { return }
                if revision == micRevision {
                    micEnabled = choice
                } else if micEnabled != choice {
                    micChoice = nil
                    error = "Microphone sharing changed. Check the switch and try again."
                    return
                }
            }
            micChoice = nil
            step = .pairing
        case .pairing:
            let target = edgeTarget
            edgePeer = knownPeers.first { $0.name == target }
            step = .edge
        case .edge:
            guard let target = edgeTarget else { return }
            let chosen = edge
            var restart = false
            guard await run({ restart = try await self.backend.saveEdge(peer: target, edge: chosen) }) else { return }
            savedEdge = chosen
            restartRequired = restartRequired || restart
            step = .done
        case .done:
            break
        }
    }

    public func skip() {
        guard canSkip else { return }
        error = nil
        skipped.insert(step)
        switch step {
        case .accessibility: step = .microphone
        case .microphone:
            micChoice = nil
            step = .pairing
        case .pairing:
            let target = completionTarget
            edgePeer = knownPeers.first { $0.name == target && matchesPairing($0) }
            if target != nil {
                skipped.remove(.pairing)
                skipped.insert(.edge)
            }
            step = .done
        default: break
        }
    }

    public func back() {
        guard canGoBack, let prev = SetupStep(rawValue: step.rawValue - 1) else { return }
        error = nil
        if step == .edge {
            edgePeer = nil
            seedEdge()
        }
        step = prev
    }

    /// Back to the start, for "Set Up Seam..." after a finished run.
    public func restart(micEnabled: Bool = false) {
        step = .welcome
        pairedPeer = nil
        pairedFingerprint = nil
        micChoice = nil
        self.micEnabled = micEnabled
        edgePeer = nil
        edge = "right"
        edgeSeededFor = nil
        seedEdge()
        savedEdge = nil
        restartRequired = false
        skipped = []
        error = nil
        refreshPermissions()
    }

    // MARK: microphone

    /// Asks for the microphone only when the person wants the feature and
    /// macOS has not asked yet. Otherwise it opens System Settings.
    public func requestMicrophone() async {
        guard wantsMic else { return }
        switch microphone {
        case .notDetermined:
            microphone = await permissions.requestMicrophone()
        case .denied, .restricted:
            permissions.openMicrophoneSettings()
        case .granted:
            break
        }
    }

    public func openAccessibilitySettings() { permissions.openAccessibilitySettings() }

    private func run(_ work: @escaping () async throws -> Void) async -> Bool {
        busy = true
        defer { busy = false }
        do {
            try await work()
            return true
        } catch {
            self.error = error.localizedDescription
            return false
        }
    }
}
