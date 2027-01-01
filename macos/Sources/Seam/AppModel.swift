import AVFoundation
import AppKit
import Carbon.HIToolbox
import ApplicationServices
import Darwin
import Observation
import ServiceManagement
import SeamKit

enum Connection: Equatable { case connecting, connected, disconnected }

enum CommandScope: Hashable {
    case loginItem, peers, seams, audio, feature(String), input, clipboard
}

/// Single source of UI state. Everything about the daemon comes through the
/// control API; the app reads no config files.
@MainActor @Observable
final class AppModel {
    private(set) var status: Status?
    private(set) var connection: Connection = .connecting
    private(set) var daemonVersion: String?
    private(set) var microphone: AVAuthorizationStatus = AVCaptureDevice.authorizationStatus(for: .audio)
    private(set) var loginItem: SMAppService.Status = SMAppService.mainApp.status
    private(set) var accessibilityGranted = false
    private(set) var commandErrors: [CommandScope: String] = [:]
    // The Displays editor reads its seam-save error through this property.
    var lastError: String? { commandErrors[.seams] }
    /// Counts `audio` events, so a `set_audio` reply can tell it is stale.
    @ObservationIgnored private var audioEvents = 0
    @ObservationIgnored private var statusEvents = 0
    @ObservationIgnored private var launchedWithInput = false
    private var foundExternalDaemon = false
    @ObservationIgnored private let permissions = SystemPermissions()
    /// A non-error message for the Peers tab, such as "restart to apply".
    var notice: String?
    @ObservationIgnored private(set) var pairing: PairController!
    @ObservationIgnored private(set) var setup: SetupFlow!
    /// The clipboard history (observable on its own).
    @ObservationIgnored private(set) var clips: ClipHistoryStore!
    /// Control+Option+V opens the clipboard history picker anywhere.
    @ObservationIgnored private var pickerHotKey: HotKey?
    /// Bumped to ask the menu bar label to open the setup window.
    private(set) var setupRequest = 0
    /// True while the setup window is on screen; it then shows any pairing
    /// instead of the Peers tab sheet.
    var setupVisible = false
    @ObservationIgnored private var checkedSetup = false
    var selectedSettingsTab = ProcessInfo.processInfo.environment["SEAM_APP_SETTINGS_TAB"] ?? "general"

    @ObservationIgnored private let alerts = SecureInputAlerts(notifier: SystemNotifier())

    let supervisor = DaemonSupervisor()
    var client: ControlClient!
    @ObservationIgnored private var signalSources: [DispatchSourceSignal] = []

    var shareInput: Bool {
        didSet {
            UserDefaults.standard.set(shareInput, forKey: "shareInput")
            updateDaemonInputMode()
        }
    }

    var inputForcedOff: Bool { !supervisor.effectiveShareInput(true) }
    private var requestedInputMode: Bool {
        supervisor.effectiveShareInput(shareInput && accessibilityGranted)
    }

    var waitingForAccessibility: Bool {
        shareInput && !inputForcedOff && !accessibilityGranted && !usesExternalDaemon
    }

    var accessibilityFallbackMessage: String {
        connection == .connected
            ? "Clipboard and audio are available. Grant Accessibility to share the keyboard and mouse."
            : "Grant Accessibility to share the keyboard and mouse. Clipboard and audio can work without it."
    }

    var usesExternalDaemon: Bool {
        if supervisor.externalDaemon || foundExternalDaemon { return true }
        if case .running = supervisor.state { return false }
        return connection == .connected
    }

    init() {
        shareInput = UserDefaults.standard.object(forKey: "shareInput") as? Bool ?? true
        accessibilityGranted = permissions.accessibilityGranted
        let client = ControlClient(socketPath: supervisor.paths.socketPath)
        self.client = client
        self.pairing = PairController(client: client)
        self.setup = SetupFlow(permissions: permissions, backend: self)
        self.clips = ClipHistoryStore(client: client)
        launchedWithInput = requestedInputMode
        if !supervisor.externalDaemon {
            foundExternalDaemon = Self.controlSocketIsListening(at: supervisor.paths.socketPath)
            if !foundExternalDaemon { supervisor.start(shareInput: launchedWithInput) }
        }
        // Quit cleanly on SIGTERM/SIGINT so the daemon does not outlive the app.
        for sig in [SIGTERM, SIGINT] {
            signal(sig, SIG_IGN)
            let src = DispatchSource.makeSignalSource(signal: sig, queue: .main)
            src.setEventHandler { [weak self] in self?.quit() }
            src.resume()
            signalSources.append(src)
        }
        NotificationCenter.default.addObserver(forName: NSApplication.willTerminateNotification,
                                               object: nil, queue: .main) { [weak self] _ in
            MainActor.assumeIsolated { self?.supervisor.stop() }
        }
        NotificationCenter.default.addObserver(forName: NSApplication.didBecomeActiveNotification,
                                               object: nil, queue: .main) { [weak self] _ in
            MainActor.assumeIsolated { self?.refreshPermissions() }
        }
        Task { [weak self] in
            while !Task.isCancelled {
                guard self != nil else { return }
                // The grant may change while System Settings is still in front.
                self?.refreshAccessibility()
                // The client emits one disconnect event per outage. Keep
                // checking if the external listener survived the first probe.
                self?.recoverExternalDaemonIfNeeded()
                do { try await Task.sleep(for: .seconds(1)) } catch { return }
            }
        }
        Task { await client.run() }
        Task { [weak self] in
            for await event in client.events { self?.apply(event) }
        }
        pickerHotKey = HotKey(keyCode: kVK_ANSI_V, modifiers: controlKey | optionKey) { [weak self] in
            guard let self else { return }
            ClipPicker.shared.toggle(model: self)
        }
    }

    /// A socket left by an exited daemon can still exist on disk. Check that
    /// something accepts connections before deciding who manages the daemon.
    private static func controlSocketIsListening(at path: String) -> Bool {
        guard FileManager.default.fileExists(atPath: path) else { return false }
        var address = sockaddr_un()
        let bytes = path.utf8CString
        guard bytes.count <= MemoryLayout.size(ofValue: address.sun_path) else { return false }
        address.sun_family = sa_family_t(AF_UNIX)
        address.sun_len = UInt8(MemoryLayout<sockaddr_un>.size)
        withUnsafeMutableBytes(of: &address.sun_path) { target in
            bytes.withUnsafeBytes { target.copyBytes(from: $0) }
        }

        let fd = socket(AF_UNIX, SOCK_STREAM, 0)
        guard fd >= 0 else { return false }
        defer { close(fd) }
        guard fcntl(fd, F_SETFL, O_NONBLOCK) == 0 else { return false }
        return withUnsafePointer(to: &address) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                Darwin.connect(fd, $0, socklen_t(MemoryLayout<sockaddr_un>.size)) == 0
            }
        }
    }

    private func recoverExternalDaemonIfNeeded() {
        guard !supervisor.externalDaemon, foundExternalDaemon, connection == .disconnected,
              !Self.controlSocketIsListening(at: supervisor.paths.socketPath) else { return }
        foundExternalDaemon = false
        launchedWithInput = requestedInputMode
        supervisor.start(shareInput: launchedWithInput)
    }

    private func apply(_ event: ControlEvent) {
        pairing.apply(event)
        clips.apply(event)
        switch event {
        case .connected(let hello, let st):
            connection = .connected
            notice = nil  // a restarted daemon has applied any pending change
            daemonVersion = hello?.version
            applyStatus(st)
            openSetupAtFirstLaunch(peers: st.peers.count)
        case .status(let st):
            applyStatus(st)
        case .audio(let a):
            audioEvents += 1
            status?.audio = a
        case .pair, .clipHistory:
            break  // handled by `pairing` and `clips`
        case .disconnected:
            statusEvents += 1
            connection = .disconnected
            status = nil
            daemonVersion = nil
            setup.setPeers([])
            alerts.reset()
            recoverExternalDaemonIfNeeded()
        }
    }

    private func applyStatus(_ status: Status) {
        statusEvents += 1
        self.status = status
        alerts.update(status)
        setup.setPeers(status.peers)
        if let enabled = status.features["mic"] { setup.setMicStatus(enabled) }
    }

    private func refreshStatus() async {
        let seenStatus = statusEvents
        let seenAudio = audioEvents
        guard let reply = try? await client.request("status"),
              var fresh = try? reply.decode(Status.self),
              connection == .connected, statusEvents == seenStatus else { return }
        if audioEvents != seenAudio { fresh.audio = status?.audio }
        applyStatus(fresh)
    }

    // MARK: derived state

    var focusDescription: String {
        guard let status else { return "No daemon" }
        if let peer = status.receivingFrom { return "Controlled by \(peer)" }
        return status.focus.isRemote ? "Keyboard on \(status.focus.peer ?? "remote")" : "Keyboard on this Mac"
    }

    var summary: String {
        switch connection {
        case .connecting: return "Starting"
        case .disconnected:
            switch supervisor.state {
            case .missingBinary: return "Daemon missing"
            case .restarting: return "Daemon restarting"
            default: return "Daemon not running"
            }
        case .connected:
            let n = status?.peers.filter(\.connected).count ?? 0
            let total = status?.peers.count ?? 0
            if total == 0 { return "No peers configured" }
            return n == 0 ? "No peer connected" : "\(n) of \(total) connected"
        }
    }

    var daemonDescription: String {
        if usesExternalDaemon {
            return connection == .connected ? "External (connected)" : "External (disconnected)"
        }
        return switch supervisor.state {
        case .stopped: "Stopped"
        case .running(let pid): "Running (pid \(pid))"
        case .restarting(let s, let code): "Exited (\(code)), restarting in \(s)s"
        case .missingBinary: "Bundled daemon not found"
        }
    }

    // MARK: commands

    private func perform(_ cmd: String, _ params: [String: JSONValue] = [:], scope: CommandScope) {
        Task {
            do {
                try await client.request(cmd, params)
                commandErrors[scope] = nil
            } catch {
                commandErrors[scope] = error.localizedDescription
            }
        }
    }

    func setFeature(_ name: String, enabled: Bool) {
        perform("set_feature", ["feature": .string(name), "enabled": .bool(enabled)], scope: .feature(name))
    }

    func forceLocal() { perform("force_local", scope: .input) }

    var connectedPeerName: String? { status?.peers.first(where: { $0.connected && $0.audioPeer != false })?.name }

    /// "Held: call in <App> on <machine>" while a call freezes audio routing.
    var heldNotice: String? {
        status?.audio?.heldNotice(localName: status?.name ?? "this Mac",
                                  peerName: connectedPeerName ?? "the remote machine")
    }

    /// Changes audio modes or the call guard. The reply is the new state,
    /// unless an `audio` event arrived after the request started: that is
    /// newer and wins.
    func setAudio(speakers: AudioMode? = nil, mic: AudioMode? = nil, callGuard: Bool? = nil) {
        let seen = audioEvents
        let seenStatus = statusEvents
        Task {
            do {
                let reply = try await client.request("set_audio", AudioState.setParams(speakers: speakers, mic: mic, callGuard: callGuard))
                let state = try reply.decode(AudioState.self)
                if audioEvents == seen, statusEvents == seenStatus { status?.audio = state }
                commandErrors[.audio] = nil
            } catch {
                commandErrors[.audio] = error.localizedDescription
            }
        }
    }

    // MARK: clipboard history

    /// Puts a history item on this Mac's clipboard; it syncs to the peer.
    func copyClip(_ item: ClipItem) {
        Task {
            let ok = await clips.copy(item)
            commandErrors[.clipboard] = ok ? nil : clips.lastError
        }
    }

    func clearClips() {
        Task {
            await clips.clear()
            commandErrors[.clipboard] = clips.lastError
        }
    }

    func showClipPicker() { ClipPicker.shared.show(model: self) }

    var clipHotKeyActive: Bool { pickerHotKey != nil }
    func removePeer(_ name: String) {
        perform("peer_remove", ["name": .string(name)], scope: .peers)
    }

    func updatePeer(_ peer: PeerInfo, addr: String?, edge: String?, allowControl: Bool) async throws {
        var params = peer.updateParams(address: addr, edge: edge)
        if allowControl != peer.allowControl {
            params["allow_control"] = .bool(allowControl)
            params["fingerprint"] = .string(peer.fingerprint)
        }
        try await peerUpdate(params)
    }

    /// Changes the dial address while preserving any existing edge.
    func setPeerAddress(_ name: String, _ address: String) async throws {
        try await peerUpdate(["name": .string(name), "addr": .string(address)])
    }

    /// Changes only the screen edge; the address is left alone.
    func setEdge(_ name: String, _ edge: String?) {
        Task {
            do {
                try await peerUpdate(["name": .string(name), "edge": edge.map(JSONValue.string) ?? .null])
                commandErrors[.peers] = nil
            } catch {
                commandErrors[.peers] = error.localizedDescription
            }
        }
    }

    func clearSeamError() {
        commandErrors[.seams] = nil
    }

    /// Persists granular monitor seam rules live without restarting the daemon.
    func saveSeams(_ rules: [SeamRuleInfo]) async -> Bool {
        let seenStatus = statusEvents
        do {
            let reply = try await client.request("set_seams", SeamRuleInfo.setSeamsParams(rules))
            guard let decoded = try? reply["seams"]?.decode([SeamRuleInfo].self) else {
                await refreshStatus()
                throw ControlError.badReply
            }
            if statusEvents == seenStatus { status?.seams = decoded }
            await refreshStatus()
            commandErrors[.seams] = nil
            return true
        } catch {
            commandErrors[.seams] = error.localizedDescription
            return false
        }
    }

    private func peerUpdate(_ params: [String: JSONValue]) async throws {
        let reply = try await client.request("peer_update", params)
        commandErrors[.peers] = nil
        if reply["restart_required"] == .bool(true) {
            notice = "The new screen edge applies after the daemon restarts."
        }
        await refreshStatus()
    }

    func restartDaemon() {
        guard !usesExternalDaemon else { return }
        notice = nil
        supervisor.restartNow()
    }

    // MARK: first-run setup

    var setupDone: Bool { FileManager.default.fileExists(atPath: supervisor.paths.setupMarker.path) }

    /// The first status of this app run decides: no peers and setup never
    /// finished opens the setup window. SEAM_APP_OPEN_SETUP=1 always opens it
    /// (a test hook).
    private func openSetupAtFirstLaunch(peers: Int) {
        guard !checkedSetup else { return }
        checkedSetup = true
        let forced = ProcessInfo.processInfo.environment["SEAM_APP_OPEN_SETUP"] == "1"
        if forced || SetupFlow.shouldOpenAtLaunch(peerCount: peers, onboarded: setupDone) {
            requestSetup()
        }
    }

    /// "Set Up Seam...": opens the window, from the start after a finished run.
    func requestSetup() {
        if setup.step == .done { setup.restart(micEnabled: status?.features["mic"] ?? setup.micEnabled) }
        setupVisible = true
        setupRequest += 1
    }

    /// The setup window closed (Finish or the close button).
    func setupClosed() {
        setupVisible = false
        markSetupDone()
        // A finished pairing is not shown again in the Peers tab; a running
        // one moves there.
        if !pairing.phase.isBusy { pairing.dismiss() }
    }

    /// Setup was finished or closed: it does not open by itself again.
    func markSetupDone() {
        let marker = supervisor.paths.setupMarker
        guard !FileManager.default.fileExists(atPath: marker.path) else { return }
        FileManager.default.createFile(atPath: marker.path, contents: Data("1\n".utf8),
                                       attributes: [.posixPermissions: 0o600])
    }

    // MARK: permissions

    func refreshPermissions() {
        refreshAccessibility()
        microphone = AVCaptureDevice.authorizationStatus(for: .audio)
        loginItem = SMAppService.mainApp.status
        setup.refreshPermissions()
    }

    private func refreshAccessibility() {
        let granted = permissions.accessibilityGranted
        if granted != accessibilityGranted {
            accessibilityGranted = granted
            setup.refreshPermissions()
        }
        updateDaemonInputMode()
    }

    private func updateDaemonInputMode() {
        let mode = requestedInputMode
        guard !usesExternalDaemon, mode != launchedWithInput else { return }
        // Let pairing finish before restarting to enable newly granted input.
        if mode, pairing.phase.isBusy { return }
        launchedWithInput = mode
        supervisor.restart(shareInput: mode)
    }

    func requestMicrophone() {
        AVCaptureDevice.requestAccess(for: .audio) { _ in
            Task { @MainActor in self.refreshPermissions() }
        }
    }

    func openPrivacyPane(_ pane: String) {
        if let url = URL(string: "x-apple.systempreferences:com.apple.preference.security?\(pane)") {
            NSWorkspace.shared.open(url)
        }
    }

    // MARK: login item

    var startsAtLogin: Bool { loginItem == .enabled }

    func setStartsAtLogin(_ on: Bool) {
        do {
            if on { try SMAppService.mainApp.register() } else { try SMAppService.mainApp.unregister() }
            commandErrors[.loginItem] = nil
        } catch {
            commandErrors[.loginItem] = error.localizedDescription
        }
        refreshPermissions()
    }

    /// Stops the daemon first and closes any sheet: `terminate` can stall
    /// behind an open sheet, and willTerminate would then never stop the
    /// daemon. A short timer ends the process if it still does.
    func quit() {
        supervisor.stop()
        pairing.closeForQuit()
        DispatchQueue.main.asyncAfter(deadline: .now() + 2) { exit(0) }
        NSApp.terminate(nil)
    }
}

extension AppModel: SetupBackend {
    /// Saves the edge and, when the daemon reads it only at start, restarts
    /// the daemon right away: during setup there is no session to keep.
    func saveEdge(peer: String, edge: String) async throws -> Bool {
        let reply = try await client.request("peer_update", ["name": .string(peer), "edge": .string(edge)])
        let restart = reply["restart_required"] == .bool(true)
        if restart { restartDaemon() }
        return restart
    }

    func setMicFeature(_ enabled: Bool) async throws {
        try await client.request("set_feature", ["feature": .string("mic"), "enabled": .bool(enabled)])
        await refreshStatus()
    }
}

/// The real permissions. Reading them never prompts; only
/// `requestMicrophone` can show the system dialog.
///
/// SEAM_APP_DENY_ACCESSIBILITY=1 reports Accessibility as not granted, a test
/// hook for showing that state on a Mac where Seam already has it.
@MainActor
final class SystemPermissions: PermissionProvider {
    private let denyAccessibility = ProcessInfo.processInfo.environment["SEAM_APP_DENY_ACCESSIBILITY"] == "1"

    var accessibilityGranted: Bool { !denyAccessibility && AXIsProcessTrusted() }

    var microphone: MicPermission {
        switch AVCaptureDevice.authorizationStatus(for: .audio) {
        case .authorized: .granted
        case .denied: .denied
        case .restricted: .restricted
        default: .notDetermined
        }
    }

    func requestMicrophone() async -> MicPermission {
        _ = await AVCaptureDevice.requestAccess(for: .audio)
        return microphone
    }

    func openAccessibilitySettings() { openPane("Privacy_Accessibility") }
    func openMicrophoneSettings() { openPane("Privacy_Microphone") }

    private func openPane(_ pane: String) {
        if let url = URL(string: "x-apple.systempreferences:com.apple.preference.security?\(pane)") {
            NSWorkspace.shared.open(url)
        }
    }
}
