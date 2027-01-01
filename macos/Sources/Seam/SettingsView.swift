import Darwin
import SwiftUI
import SeamKit

struct SettingsView: View {
    let model: AppModel
    @Environment(\.colorScheme) private var colorScheme

    private enum Tab: String, CaseIterable, Identifiable {
        case general, peers, displays, features, audio, permissions, about

        var id: String { rawValue }
        var title: String { rawValue.capitalized }
        var symbol: String {
            switch self {
            case .general: "gearshape"
            case .peers: "display.2"
            case .displays: "rectangle.3.group"
            case .features: "switch.2"
            case .audio: "speaker.wave.2"
            case .permissions: "lock.shield"
            case .about: "info.circle"
            }
        }
    }

    private var tab: Tab { Tab(rawValue: model.selectedSettingsTab) ?? .general }

    var body: some View {
        HStack(spacing: 0) {
            sidebar
            Divider()
            VStack(alignment: .leading, spacing: 0) {
                Text(tab == .audio ? "Audio & Call Guard" : tab.title)
                    .font(.title2.bold())
                    .accessibilityAddTraits(.isHeader)
                    .padding(.horizontal, 20)
                    .padding(.top, 16)
                    .padding(.bottom, 8)
                ZStack {
                    // Keep unsaved seam edits when switching Settings sections.
                    ArrangementTab(model: model)
                        .opacity(tab == .displays ? 1 : 0)
                        .allowsHitTesting(tab == .displays)
                        .disabled(tab != .displays)
                        .accessibilityHidden(tab != .displays)
                    detail
                }
                .frame(maxWidth: .infinity, maxHeight: .infinity)
            }
            .background(Color(nsColor: .windowBackgroundColor))
        }
        .frame(minWidth: 720, idealWidth: 780, minHeight: 580, idealHeight: 720)
        .toolbarBackground(Color(nsColor: .windowBackgroundColor), for: .windowToolbar)
        .toolbarBackground(.visible, for: .windowToolbar)
        .onAppear { model.refreshPermissions() }
    }

    private var sidebar: some View {
        VStack(spacing: 3) {
            ForEach(Tab.allCases) { item in
                if item == .peers || item == .permissions {
                    Text(item == .peers ? "Sharing" : "System")
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(.secondary)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(.leading, 10)
                        .padding(.top, 14)
                        .padding(.bottom, 3)
                        .accessibilityAddTraits(.isHeader)
                }
                Button {
                    model.selectedSettingsTab = item.rawValue
                } label: {
                    HStack(spacing: 10) {
                        Image(systemName: item.symbol)
                            .frame(width: 20)
                            .foregroundStyle(item == tab ? Color.accentColor : .secondary)
                        Text(item.title).fontWeight(item == tab ? .medium : .regular)
                        Spacer(minLength: 0)
                    }
                    .padding(.horizontal, 9)
                    .padding(.vertical, 7)
                    .background(item == tab ? Color.accentColor.opacity(0.16) : .clear,
                                in: RoundedRectangle(cornerRadius: 6))
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityAddTraits(item == tab ? .isSelected : [])
            }
            Spacer(minLength: 0)
        }
        .padding(.horizontal, 10)
        .padding(.top, 14)
        .frame(width: 172)
        .background(
            ZStack {
                Color(nsColor: .windowBackgroundColor)
                Color.black.opacity(colorScheme == .dark ? 0.18 : 0.035)
            }
        )
    }

    @ViewBuilder private var detail: some View {
        switch tab {
        case .general: GeneralTab(model: model)
        case .peers: PeersTab(model: model)
        case .displays: EmptyView()
        case .features: FeaturesTab(model: model)
        case .audio: AudioTab(model: model)
        case .permissions: PermissionsTab(model: model)
        case .about: AboutTab(model: model)
        }
    }
}

private func formFooter(_ text: String, color: Color = .secondary) -> some View {
    Text(text)
        .font(.callout)
        .foregroundStyle(color)
        .multilineTextAlignment(.leading)
        .frame(maxWidth: .infinity, alignment: .leading)
}

// MARK: General

private struct GeneralTab: View {
    let model: AppModel

    var body: some View {
        Form {
            if model.connection == .disconnected {
                Section {
                    Button("Check Connection…") { model.selectedSettingsTab = "about" }
                } header: {
                    Text(model.summary)
                } footer: {
                    formFooter("Sharing controls are unavailable until Seam reconnects. See About for the helper status and log.")
                }
            } else if model.status?.peers.isEmpty == true {
                Section {
                    Button("Pair a Machine…") {
                        model.selectedSettingsTab = "peers"
                        model.pairing.sheetOpen = true
                    }
                    .disabled(model.setupVisible)
                } header: {
                    Text("Connect your first machine")
                } footer: {
                    formFooter("Choose Listen on the other Mac or run seam pair --accept on Linux. Compare the codes on both screens.")
                }
            }
            Section {
                Toggle("Start Seam at login", isOn: Binding(
                    get: { model.startsAtLogin },
                    set: { model.setStartsAtLogin($0) }
                ))
            } footer: {
                if model.loginItem == .requiresApproval {
                    formFooter("Approve Seam in System Settings under General > Login Items.")
                }
            }
            Section {
                Toggle("Share keyboard and mouse", isOn: Binding(
                    get: {
                        model.usesExternalDaemon ? model.status?.input == true : model.shareInput && !model.inputForcedOff
                    },
                    set: { model.shareInput = $0 }))
                    .disabled(model.inputForcedOff || model.usesExternalDaemon)
                if model.waitingForAccessibility {
                    Button("Review Permissions…") { model.selectedSettingsTab = "permissions" }
                }
            } header: {
                Text("Keyboard and mouse")
            } footer: {
                formFooter(inputNote)
            }
            Section {
                LabeledContent("Take input back") {
                    Text("Control + Option + Esc")
                }
                LabeledContent("Clipboard history") {
                    Text(model.clipHotKeyActive ? "Control + Option + V" : "Shortcut unavailable")
                }
            } header: {
                Text("Shortcuts")
            }
            if let error = model.commandErrors[.loginItem] {
                CommandErrorLabel(message: error)
            }
        }
        .formStyle(.grouped)
        .scrollContentBackground(.hidden)
    }

    private var inputNote: String {
        if model.inputForcedOff { return "Input sharing was disabled at launch." }
        if model.usesExternalDaemon { return "The external daemon controls keyboard and mouse sharing." }
        if model.waitingForAccessibility { return model.accessibilityFallbackMessage }
        if !model.shareInput { return "Clipboard and audio are available while input sharing is off." }
        return "Changing this setting restarts the daemon. Clipboard and audio can work with input sharing off."
    }
}

// MARK: Peers

private struct PeersTab: View {
    let model: AppModel
    @State private var editing: PeerInfo?
    @State private var removing: PeerInfo?

    var body: some View {
        VStack(spacing: 0) {
            if let status = model.status, !status.peers.isEmpty {
                Form {
                    Section {
                        ForEach(status.peers) { peer in
                            PeerRow(
                                peer: peer,
                                seamCount: status.seams.filter { $0.peer == peer.name }.count,
                                onEdge: { model.setEdge(peer.name, $0) },
                                onArrange: { model.selectedSettingsTab = "displays" },
                                onEdit: { editing = peer },
                                onRemove: { removing = peer }
                            )
                        }
                    } header: {
                        Text("Paired machines")
                    } footer: {
                        formFooter("Choose a whole screen edge here. For part of an edge or multiple displays, use Displays.")
                    }
                    Section {
                        Button("Arrange Displays…") { model.selectedSettingsTab = "displays" }
                    }
                }
                .formStyle(.grouped)
                .scrollContentBackground(.hidden)
            } else {
                ContentUnavailableView(
                    model.connection == .connected ? "Pair your first machine" : model.summary,
                    systemImage: "display.2",
                    description: Text(model.connection == .connected
                                      ? "Start Seam on both machines. Choose Pair a Machine below and compare the six digits on both screens."
                                      : "Peers appear when the daemon is connected."))
            }
            Divider()
            VStack(alignment: .leading, spacing: 8) {
                if let error = model.commandErrors[.peers] {
                    CommandErrorLabel(message: error)
                }
                HStack {
                    Button("Pair a Machine…") { model.pairing.sheetOpen = true }
                        .buttonStyle(.borderedProminent)
                        .disabled(model.connection != .connected || model.setupVisible)
                    if model.setupVisible {
                        Text("Continue pairing in Set Up Seam.").font(.callout).foregroundStyle(.secondary)
                    } else if let notice = model.notice {
                        Text(notice).font(.callout).foregroundStyle(.secondary)
                        Button("Restart Daemon") { model.restartDaemon() }
                            .disabled(model.usesExternalDaemon)
                    }
                    Spacer(minLength: 0)
                }
            }
            .padding(.horizontal, 20)
            .padding(.vertical, 12)
        }
        .sheet(isPresented: Binding(
            // Waits while Edit is open; the setup window shows its own.
            get: { model.pairing.sheetOpen && editing == nil && !model.setupVisible },
            set: { if !$0 { model.pairing.dismiss() } })) {
            PairSheet(model: model)
        }
        .sheet(item: $editing) { peer in
            EditPeerSheet(model: model, peer: peer)
        }
        .confirmationDialog("Remove \(removing?.name ?? "peer")?", isPresented: Binding(
            get: { removing != nil }, set: { if !$0 { removing = nil } }), presenting: removing) { peer in
            Button("Remove", role: .destructive) { model.removePeer(peer.name) }
        } message: { _ in
            Text("This also removes its display seams. To reconnect, pair this machine again.")
        }
    }
}

private struct PeerRow: View {
    let peer: PeerInfo
    let seamCount: Int
    let onEdge: (String?) -> Void
    let onArrange: () -> Void
    let onEdit: () -> Void
    let onRemove: () -> Void

    var body: some View {
        HStack(spacing: 10) {
            Circle()
                .fill(peer.connected ? Color.green : .secondary.opacity(0.42))
                .frame(width: 8, height: 8)
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 3) {
                HStack(spacing: 8) {
                    Text(peer.name).font(.headline).lineLimit(1).help(peer.name)
                    Text(connectionLabel)
                        .font(.callout.monospacedDigit())
                        .foregroundStyle(.secondary)
                        .fixedSize()
                }
                Text(peer.addressDescription)
                    .font(.callout).foregroundStyle(.secondary)
                    .lineLimit(2).truncationMode(.middle)
                    .help(peer.addressDescription)
            }
            Spacer(minLength: 8)
            Group {
                if seamCount > 0 {
                    Button(seamCount == 1 ? "1 seam…" : "\(seamCount) seams…", action: onArrange)
                        .help("Open the display arrangement")
                } else {
                    Picker("Edge", selection: Binding(
                        get: { peer.edge ?? "none" },
                        set: { onEdge($0 == "none" ? nil : $0) })) {
                        Text("Not set").tag("none")
                        Text("Left").tag("left")
                        Text("Right").tag("right")
                        Text("Top").tag("top")
                        Text("Bottom").tag("bottom")
                    }
                    .labelsHidden()
                    .help("Which side of this Mac’s screen the peer sits on")
                    .accessibilityLabel("Screen edge for \(peer.name)")
                }
            }
            .frame(width: 96, alignment: .trailing)
            Button("Edit…", action: onEdit)
                .accessibilityLabel("Edit \(peer.name)")
            Button(role: .destructive, action: onRemove) {
                Image(systemName: "trash")
            }
            .buttonStyle(.borderless)
            .foregroundStyle(.secondary)
            .help("Remove \(peer.name)")
            .accessibilityLabel("Remove \(peer.name)")
        }
        .padding(.vertical, 3)
    }

    private var connectionLabel: String {
        guard peer.connected else { return "Offline" }
        if peer.acceptsInput == false { return "Connected · Input off" }
        return peer.latencyMs.map { "Connected · \($0) ms" } ?? "Connected"
    }
}

/// The numeric socket addresses accepted by the daemon's peer_update command.
enum PeerAddress {
    static let hint = "Enter a numeric IP address and port, such as 192.0.2.10:7461 or [2001:db8::1]:7461."

    static func isValid(_ value: String) -> Bool {
        guard let separator = value.lastIndex(of: ":") else { return false }
        let port = value[value.index(after: separator)...]
        guard !port.isEmpty, port.utf8.allSatisfy({ (48...57).contains($0) }),
              let number = UInt16(port), number > 0 else { return false }

        let host = value[..<separator]
        if host.hasPrefix("["), host.hasSuffix("]") {
            let parts = host.dropFirst().dropLast().split(separator: "%", omittingEmptySubsequences: false)
            guard let address = parts.first, parts.count <= 2 else { return false }
            if parts.count == 2 {
                let scope = parts[1]
                guard scope.utf8.allSatisfy({ (48...57).contains($0) }), UInt32(scope) != nil else { return false }
            }
            if address.contains("."), let lastColon = address.lastIndex(of: ":") {
                guard isIPv4(address[address.index(after: lastColon)...]) else { return false }
            }
            var ipv6 = in6_addr()
            return !address.utf8.contains(0) && inet_pton(AF_INET6, String(address), &ipv6) == 1
        }

        return isIPv4(host)
    }

    private static func isIPv4(_ host: Substring) -> Bool {
        let octets = host.split(separator: ".", omittingEmptySubsequences: false)
        return octets.count == 4 && octets.allSatisfy { octet in
            (octet.first != "0" || octet.count == 1)
                && octet.utf8.allSatisfy { (48...57).contains($0) }
                && UInt8(octet) != nil
        }
    }
}

private struct EditPeerSheet: View {
    let model: AppModel
    let peer: PeerInfo
    @Environment(\.dismiss) private var dismiss
    @State private var allowControl: Bool
    @State private var addr: String
    @State private var edge: String
    @State private var saving = false
    @State private var error: String?

    init(model: AppModel, peer: PeerInfo) {
        self.model = model
        self.peer = peer
        _allowControl = State(initialValue: peer.allowControl)
        _addr = State(initialValue: peer.addr ?? "")
        _edge = State(initialValue: peer.edge ?? "none")
    }

    private var address: String { addr.trimmingCharacters(in: .whitespacesAndNewlines) }
    private var valid: Bool { address.isEmpty || PeerAddress.isValid(address) }
    private var samePeer: Bool {
        model.status?.peers.contains { $0.name == peer.name && $0.fingerprint == peer.fingerprint } == true
    }
    private var changed: Bool { allowControl != peer.allowControl || address != (peer.addr ?? "") || edge != (peer.edge ?? "none") }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            Text("Edit \(peer.name)")
                .font(.title2.bold())
                .padding(20)
            Form {
                Section {
                    TextField("Dial address", text: $addr, prompt: Text("192.0.2.10:7461"))
                    Picker("Screen edge", selection: $edge) {
                        Text("Not set").tag("none")
                        Text("Left").tag("left")
                        Text("Right").tag("right")
                        Text("Top").tag("top")
                        Text("Bottom").tag("bottom")
                    }
                    Toggle("Allow control of this Mac", isOn: $allowControl)
                } footer: {
                    formFooter(valid ? "Enable only for a trusted Mac. It can use its keyboard and pointer here. One Mac needs a dial address."
                                     : PeerAddress.hint, color: valid ? .secondary : .orange)
                }
            }
            .formStyle(.grouped)
            .scrollContentBackground(.hidden)
            .disabled(saving)
            .frame(height: 228)

            Divider()
            VStack(alignment: .leading, spacing: 10) {
                if !samePeer {
                    CommandErrorLabel(message: "This peer is no longer available. Close the editor and check Peers.")
                } else if let error {
                    CommandErrorLabel(message: error)
                }
                HStack {
                    Spacer()
                    Button("Cancel") { dismiss() }
                        .keyboardShortcut(.cancelAction)
                        .disabled(saving)
                    Button(saving ? "Saving…" : "Save", action: save)
                        .buttonStyle(.borderedProminent)
                        .keyboardShortcut(.defaultAction)
                        .disabled(!valid || !samePeer || !changed || saving)
                }
            }
            .padding(.horizontal, 20)
            .padding(.vertical, 12)
        }
        .frame(width: 456)
        .interactiveDismissDisabled(saving)
    }

    private func save() {
        guard valid, samePeer, changed, !saving else { return }
        saving = true
        error = nil
        Task {
            defer { saving = false }
            do {
                try await model.updatePeer(peer, addr: address.isEmpty ? nil : address,
                                           edge: edge == "none" ? nil : edge, allowControl: allowControl)
                dismiss()
            } catch {
                self.error = error.localizedDescription
            }
        }
    }
}

// MARK: Features

/// Local status reports the Mac's choice only. Linux requires its own opt-in.
struct LinuxMicHelp: View {
    var body: some View {
        DisclosureGroup("Also enable the microphone on Linux") {
            VStack(alignment: .leading, spacing: 5) {
                Text("With Seam running, run this once in a Linux terminal. Choose “Seam mic” as your input there.")
                Text(verbatim: #"seam ctl '{"cmd":"set_feature","feature":"mic","enabled":true}'"#)
                    .font(.system(.caption, design: .monospaced))
                    .textSelection(.enabled)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .fixedSize(horizontal: false, vertical: true)
        }
        .font(.callout)
    }
}

private struct FeaturesTab: View {
    let model: AppModel
    private static let labels: [(key: String, title: String, note: String)] = [
        ("clipboard", "Clipboard", "Copy on one machine, paste on the other."),
        ("speakers", "Speakers", "Play the other machine’s audio here."),
        ("mic", "Microphone", "Send this Mac’s microphone to the other machine."),
    ]

    var body: some View {
        Form {
            ForEach(Self.labels, id: \.key) { item in
                Section {
                    Toggle(item.title, isOn: Binding(
                        get: { model.status?.features[item.key] ?? false },
                        set: { model.setFeature(item.key, enabled: $0) }))
                        .disabled(model.status == nil)
                    if item.key == "mic", model.status?.features["mic"] == true {
                        LinuxMicHelp()
                    }
                } footer: {
                    if let error = model.commandErrors[.feature(item.key)] {
                        CommandErrorLabel(message: error)
                            .multilineTextAlignment(.leading)
                            .frame(maxWidth: .infinity, alignment: .leading)
                    } else {
                        formFooter(item.note)
                    }
                }
            }
        }
        .formStyle(.grouped)
        .scrollContentBackground(.hidden)
    }
}

// MARK: Audio

private struct AudioTab: View {
    let model: AppModel

    var body: some View {
        VStack(spacing: 0) {
            if let held = model.heldNotice {
                Label {
                    Text(held).foregroundStyle(.primary)
                } icon: {
                    Image(systemName: "phone.fill").foregroundStyle(.orange)
                }
                .font(.callout)
                .multilineTextAlignment(.leading)
                .padding(.horizontal, 10)
                .padding(.vertical, 7)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(.orange.opacity(0.12), in: RoundedRectangle(cornerRadius: 6))
                .overlay(RoundedRectangle(cornerRadius: 6).strokeBorder(.orange.opacity(0.28)))
                .padding(.horizontal, 20)
            }
            audioForm
        }
    }

    private var audioForm: some View {
        Form {
            if let status = model.status, let audio = status.audio {
                let peer = model.connectedPeerName ?? "the remote machine"
                Section {
                    Toggle("Play audio from \(peer) on this Mac", isOn: featureBinding("speakers"))
                    modePicker("Mode", selection: Binding(get: { audio.speakersMode },
                                                          set: { model.setAudio(speakers: $0) }))
                    routingRow(status, microphone: false, routed: audio.speakersRouted)
                } header: {
                    Label("Speakers", systemImage: "speaker.wave.2")
                } footer: {
                    VStack(alignment: .leading) {
                        formFooter(audio.speakersMode == .manual
                                   ? "Manual keeps speakers routed here while sharing is on and the peer is connected."
                                   : "Automatic follows the keyboard and mouse to \(peer).")
                        if let error = model.commandErrors[.feature("speakers")] {
                            CommandErrorLabel(message: error)
                                .multilineTextAlignment(.leading)
                        }
                    }
                }
                Section {
                    Toggle("Use this Mac’s mic on \(peer)", isOn: featureBinding("mic"))
                    modePicker("Mode", selection: Binding(get: { audio.micMode },
                                                          set: { model.setAudio(mic: $0) }))
                    routingRow(status, microphone: true, routed: audio.micRouted)
                    if status.features["mic"] == true && model.microphone != .authorized && !model.usesExternalDaemon {
                        Button("Review Microphone Access…") { model.selectedSettingsTab = "permissions" }
                    }
                    if status.features["mic"] == true { LinuxMicHelp() }
                } header: {
                    Label("Microphone", systemImage: "mic")
                } footer: {
                    VStack(alignment: .leading) {
                        formFooter(audio.micMode == .manual
                                   ? "Manual keeps the mic in use while sharing is on and the peer is connected."
                                   : "Automatic shares the mic when you move to \(peer).")
                        if let error = model.commandErrors[.feature("mic")] {
                            CommandErrorLabel(message: error)
                                .multilineTextAlignment(.leading)
                        }
                    }
                }
                Section {
                    Toggle(isOn: Binding(
                        get: { audio.callGuard },
                        set: { model.setAudio(callGuard: $0) })) {
                        VStack(alignment: .leading, spacing: 2) {
                            Text("Keep audio routes during calls")
                            Text("Automatic routes stay on or off until the call ends on either machine.")
                                .font(.callout).foregroundStyle(.secondary)
                        }
                    }
                    callRow("This Mac", audio.localCall)
                    if let name = model.connectedPeerName {
                        callRow(name, audio.peerCall)
                    }
                } header: {
                    Label("Call Guard", systemImage: "phone")
                }
            } else {
                Section {
                    Text(model.status == nil
                         ? "Audio settings appear when the daemon is connected."
                         : "Update the Seam daemon to use Manual and Automatic audio modes.")
                }
            }
            if let error = model.commandErrors[.audio] {
                CommandErrorLabel(message: error)
            }
        }
        .formStyle(.grouped)
        .scrollContentBackground(.hidden)
    }

    private func featureBinding(_ key: String) -> Binding<Bool> {
        Binding(get: { model.status?.features[key] ?? false },
                set: { model.setFeature(key, enabled: $0) })
    }

    // Takes a ready Binding rather than a `@MainActor (AudioMode) -> Void`
    // setter: passing that function value as Binding's setter crashes the
    // Swift 6.3 compiler in IRGen (GitHub's macos-latest runner).
    private func modePicker(_ title: String, selection: Binding<AudioMode>) -> some View {
        Picker(title, selection: selection) {
            Text("Manual").tag(AudioMode.manual)
            Text("Automatic").tag(AudioMode.auto)
        }
    }

    private func routingRow(_ status: Status, microphone: Bool, routed: Bool) -> some View {
        let active = routed && model.connectedPeerName != nil
        return LabeledContent("Route") {
            Label(status.audioRoute(microphone: microphone),
                  systemImage: active ? "checkmark.circle.fill" : "minus.circle")
                .foregroundStyle(active ? Color.green : .secondary)
        }
    }

    private func callRow(_ machine: String, _ call: CallState) -> some View {
        LabeledContent {
            Text(call.appList.map { "Call in \($0)" } ?? "No call")
                .foregroundStyle(call.active ? .primary : .secondary)
                .lineLimit(1)
        } label: {
            Label {
                Text(machine)
            } icon: {
                Image(systemName: call.active ? "phone.fill" : "phone")
                    .foregroundStyle(call.active ? Color.green : .secondary)
            }
        }
    }
}

// MARK: Permissions

private struct PermissionsTab: View {
    let model: AppModel

    var body: some View {
        Form {
            Section {
                permissionStatus(model.accessibilityGranted ? "Granted" : "Not granted",
                                 granted: model.accessibilityGranted)
                Button("Open Accessibility Settings") { model.openPrivacyPane("Privacy_Accessibility") }
            } header: {
                Text("Accessibility")
            } footer: {
                formFooter("Allows Seam to capture the keyboard and mouse for the other machine.")
            }
            Section {
                permissionStatus(micText, granted: model.microphone == .authorized)
                HStack {
                    if model.microphone == .notDetermined {
                        Button("Request Access") { model.requestMicrophone() }
                    }
                    Button("Open Microphone Settings") { model.openPrivacyPane("Privacy_Microphone") }
                }
            } header: {
                Text("Microphone")
            } footer: {
                formFooter("Allows Seam to send this Mac’s microphone audio to the other machine.")
            }
        }
        .formStyle(.grouped)
        .scrollContentBackground(.hidden)
    }

    private func permissionStatus(_ text: String, granted: Bool) -> some View {
        LabeledContent("Status") {
            Label {
                Text(text)
            } icon: {
                Image(systemName: granted ? "checkmark.circle.fill" : "exclamationmark.circle")
                    .foregroundStyle(granted ? Color.green : .orange)
            }
        }
    }

    private var micText: String {
        switch model.microphone {
        case .authorized: "Granted"
        case .denied: "Not granted"
        case .restricted: "Restricted"
        case .notDetermined: "Not requested"
        @unknown default: "Unknown"
        }
    }
}

// MARK: About and diagnostics

private struct AboutTab: View {
    let model: AppModel
    @State private var log = ""
    @State private var showCopied = false

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            GroupBox {
                VStack(alignment: .leading, spacing: 8) {
                    metadataRow("Seam for Mac") {
                        HStack {
                            Text(Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? "Local build")
                            Text("[Releases](https://github.com/buddyh/seam/releases/latest)")
                        }
                    }
                    Divider()
                    metadataRow("Machine") { Text(model.status?.name ?? "Unavailable") }
                    Divider()
                    metadataRow("Daemon") { Text(model.daemonDescription) }
                    Divider()
                    metadataRow("Daemon version") { Text(model.daemonVersion ?? "Unavailable") }
                    Divider()
                    metadataRow("Fingerprint") {
                        HStack(alignment: .firstTextBaseline, spacing: 8) {
                            let fingerprint = model.status?.fingerprint ?? ""
                            Text(fingerprint.isEmpty ? "Unavailable" : fingerprint)
                                .font(.system(.caption, design: .monospaced))
                                .textSelection(.enabled)
                                .fixedSize(horizontal: false, vertical: true)
                            Button(showCopied ? "Copied" : "Copy") {
                                NSPasteboard.general.clearContents()
                                showCopied = NSPasteboard.general.setString(fingerprint, forType: .string)
                            }
                            .controlSize(.small)
                            .accessibilityLabel(showCopied ? "Fingerprint copied" : "Copy fingerprint")
                            .disabled(fingerprint.isEmpty || showCopied)
                        }
                    }
                }
                .padding(6)
            }
            .fixedSize(horizontal: false, vertical: true)

            HStack {
                Text("Daemon log").font(.headline)
                Spacer()
                Button("Refresh") { log = model.supervisor.logTail() }
                Button("Show in Finder") {
                    NSWorkspace.shared.activateFileViewerSelecting([model.supervisor.paths.logFile])
                }
            }

            ScrollView {
                Text(log.isEmpty ? "No log output yet." : log)
                    .font(.system(.caption, design: .monospaced))
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .textSelection(.enabled)
                    .padding(10)
            }
            .background(.quaternary.opacity(0.4), in: RoundedRectangle(cornerRadius: 6))
        }
        .padding(.horizontal, 20)
        .padding(.top, 8)
        .padding(.bottom, 18)
        .onAppear { log = model.supervisor.logTail() }
        .task(id: showCopied) {
            guard showCopied else { return }
            do { try await Task.sleep(for: .seconds(2)) } catch { return }
            showCopied = false
        }
    }

    private func metadataRow(_ label: String, @ViewBuilder value: () -> some View) -> some View {
        HStack(alignment: .firstTextBaseline) {
            Text(label).foregroundStyle(.secondary)
            Spacer(minLength: 16)
            value().multilineTextAlignment(.trailing)
        }
    }
}

/// Inline command feedback used in settings and pairing.
struct CommandErrorLabel: View {
    let message: String

    var body: some View {
        Label(message, systemImage: "exclamationmark.circle.fill")
            .font(.callout)
            .foregroundStyle(.red)
            .fixedSize(horizontal: false, vertical: true)
    }
}
