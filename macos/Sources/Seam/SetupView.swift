import SwiftUI
import SeamKit

enum SetupWindow {
    static let id = "setup"
    static let title = "Set Up Seam"

    @MainActor static func open(_ openWindow: OpenWindowAction) {
        openWindow(id: id)
        NSApp.activate(ignoringOtherApps: true)
    }
}

/// The first-run setup window. The steps and their rules live in
/// `SetupFlow`; pairing reuses the Pair a Machine sheet's content.
struct SetupView: View {
    let model: AppModel
    @Environment(\.dismissWindow) private var dismissWindow
    private var flow: SetupFlow { model.setup }

    var body: some View {
        VStack(spacing: 0) {
            StepBar(current: flow.step, skipped: flow.skipped)
                .padding(.horizontal, 24).padding(.top, 18).padding(.bottom, 14)
            Divider()
            ScrollView {
                page
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(.horizontal, 24).padding(.vertical, 20)
            }
            Divider()
            buttons.padding(.horizontal, 24).padding(.vertical, 12)
        }
        .frame(width: 600, height: 470)
        .onAppear {
            model.setupVisible = true
            model.refreshPermissions()
        }
        // A closed Window scene keeps its view, so onDisappear is not
        // reliable here: watch the window itself (Finish and the close button).
        .onReceive(NotificationCenter.default.publisher(for: NSWindow.willCloseNotification)) { note in
            guard (note.object as? NSWindow)?.title == SetupWindow.title else { return }
            model.setupClosed()
        }
        .onChange(of: model.pairing.phase) { _, phase in
            if case .finished(.done(let name, let fingerprint)) = phase {
                flow.paired(name: name, fingerprint: fingerprint)
            }
        }
    }

    @ViewBuilder private var page: some View {
        switch flow.step {
        case .welcome: WelcomePage()
        case .accessibility: AccessibilityPage(model: model)
        case .microphone: MicrophonePage(flow: flow, mode: model.status?.audio?.micMode)
        case .pairing: PairingPage(model: model)
        case .edge: EdgePage(flow: flow)
        case .done: DonePage(model: model)
        }
    }

    private var pairingBusy: Bool { flow.step == .pairing && model.pairing.phase.isBusy }

    private var canContinue: Bool { flow.canContinue && !pairingBusy }

    private var skipTitle: String {
        guard flow.step == .pairing else { return "Skip" }
        return flow.completionTarget == nil ? "Pair Later" : "Set Edge Later"
    }

    private var buttons: some View {
        HStack {
            if flow.canGoBack {
                Button("Back") { leavePairing(); flow.back() }
                    .disabled(pairingBusy)
            }
            Spacer()
            if flow.step == .edge && !flow.busy && !flow.canContinue {
                StatusLine(kind: .warn, text: "Peer unavailable. Go back to check pairing.")
            } else if let err = flow.error {
                Label(err, systemImage: "exclamationmark.triangle.fill")
                    .foregroundStyle(.red).font(.callout).lineLimit(2)
            }
            if flow.canSkip {
                Button(skipTitle) { leavePairing(); flow.skip() }
                    .disabled(pairingBusy)
            }
            if flow.step == .done {
                Button("Finish") { dismissWindow(id: SetupWindow.id) }
                    .buttonStyle(.borderedProminent)
                    .keyboardShortcut(.defaultAction)
            } else {
                Button(flow.step == .welcome ? "Get Started" : "Continue") {
                    leavePairing()
                    Task { await flow.next() }
                }
                .buttonStyle(.borderedProminent)
                .keyboardShortcut(.defaultAction)
                .disabled(!canContinue)
            }
        }
        .controlSize(.large)
    }

    /// A finished pairing is cleared when the person moves on, so the Peers
    /// tab does not show it again later.
    private func leavePairing() {
        if flow.step == .pairing, !model.pairing.phase.isBusy { model.pairing.dismiss() }
    }
}

// MARK: progress

private struct StepBar: View {
    let current: SetupStep
    let skipped: Set<SetupStep>

    private func wasSkipped(_ step: SetupStep) -> Bool {
        step < current && (skipped.contains(step) || (step == .edge && skipped.contains(.pairing)))
    }

    var body: some View {
        HStack(spacing: 6) {
            ForEach(SetupStep.allCases, id: \.self) { step in
                HStack(spacing: 5) {
                    Image(systemName: icon(step))
                        .foregroundStyle(step <= current && !wasSkipped(step) ? Color.accentColor : Color.secondary)
                    Text(step.title)
                        .font(.callout.weight(step == current ? .semibold : .regular))
                        .foregroundStyle(step == current ? .primary : .secondary)
                        .lineLimit(1).fixedSize()
                }
                if step != .done {
                    Rectangle().fill(Color.secondary.opacity(0.28))
                        .frame(height: 1).frame(minWidth: 6, maxWidth: .infinity)
                }
            }
        }
        .accessibilityElement(children: .ignore)
        .accessibilityLabel("Step \(current.rawValue + 1) of \(SetupStep.allCases.count): \(current.title)")
    }

    private func icon(_ step: SetupStep) -> String {
        if wasSkipped(step) { return "minus.circle" }
        if step < current { return "checkmark.circle.fill" }
        return step == current ? "circle.inset.filled" : "circle"
    }
}

// MARK: pages

private struct PageHeader: View {
    let symbol: String
    let title: String
    /// Markdown, so commands can be set in code style.
    let subtitle: LocalizedStringKey

    var body: some View {
        HStack(alignment: .top, spacing: 16) {
            Image(systemName: symbol)
                .font(.system(size: 34, weight: .regular))
                .foregroundStyle(Color.accentColor)
                .frame(width: 48)
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 6) {
                Text(title).font(.title2.bold())
                Text(subtitle).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
            }
        }
        .padding(.bottom, 6)
    }
}

/// A status line with a symbol: granted, missing or neutral.
private struct StatusLine: View {
    enum Kind { case good, warn, neutral }
    let kind: Kind
    let text: String

    var body: some View {
        Label {
            Text(text)
        } icon: {
            switch kind {
            case .good: Image(systemName: "checkmark.circle.fill").foregroundStyle(.green)
            case .warn: Image(systemName: "exclamationmark.circle.fill").foregroundStyle(.orange)
            case .neutral: Image(systemName: "minus.circle").foregroundStyle(.secondary)
            }
        }
    }
}

private struct WelcomePage: View {
    var body: some View {
        VStack(alignment: .leading, spacing: 18) {
            PageHeader(symbol: "display.2", title: "Welcome to Seam",
                       subtitle: "Move the pointer across a screen edge to use this Mac’s keyboard and mouse on another Mac or a Linux machine. Press **Control + Option + Esc** to return to this Mac.")
            GroupBox {
                VStack(alignment: .leading, spacing: 12) {
                    checklistRow("Allow Accessibility to share the keyboard and mouse", symbol: "hand.raised")
                    checklistRow("Choose whether to share the microphone", symbol: "mic")
                    checklistRow("Pair with the other machine using a 6-digit code", symbol: "link")
                    checklistRow("Pick which side of this Mac it sits on", symbol: "rectangle.split.2x1")
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(8)
            }
            Text("Install Seam on both Macs, or use Linux with Hyprland. [Install Seam on Linux](https://github.com/buddyh/seam#linux) before pairing. You can finish later from this Mac’s menu bar.")
                .font(.callout).foregroundStyle(.secondary)
        }
    }

    private func checklistRow(_ text: String, symbol: String) -> some View {
        HStack(spacing: 12) {
            Image(systemName: symbol)
                .frame(width: 20)
                .foregroundStyle(Color.accentColor)
                .accessibilityHidden(true)
            Text(text)
        }
    }
}

private struct AccessibilityPage: View {
    let model: AppModel
    private var flow: SetupFlow { model.setup }

    var body: some View {
        VStack(alignment: .leading, spacing: 16) {
            PageHeader(symbol: "hand.raised", title: "Allow Accessibility",
                       subtitle: "Seam reads the keyboard and mouse while the pointer is on the other machine, and sends them there. macOS allows that only for apps you turn on under Accessibility.")
            GroupBox {
                VStack(alignment: .leading, spacing: 10) {
                    if flow.accessibility {
                        StatusLine(kind: .good, text: "Seam has Accessibility access.")
                    } else {
                        StatusLine(kind: .warn, text: "Not allowed yet.")
                        Text("Open Privacy & Security, Accessibility, and turn on Seam. If Seam is not in the list, click the add button and choose Seam. This page updates by itself.")
                            .font(.callout).foregroundStyle(.secondary)
                            .fixedSize(horizontal: false, vertical: true)
                        Button("Open Accessibility Settings") { flow.openAccessibilitySettings() }
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(6)
            }
            if !flow.accessibility {
                Text(model.accessibilityFallbackMessage)
                    .font(.callout).foregroundStyle(.secondary)
            }
        }
    }
}

private struct MicrophonePage: View {
    @Bindable var flow: SetupFlow
    let mode: AudioMode?

    private var description: LocalizedStringKey {
        switch mode {
        case .auto: "In Automatic mode, your microphone follows the keyboard to Linux. Call Guard can keep the current route during a call."
        case .manual: "Manual mode shares your microphone with Linux even while you work on this Mac. Turn sharing off to stop it."
        case nil: "Share this Mac’s microphone with Linux. You can check routing in Settings, Audio."
        }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 16) {
            PageHeader(symbol: "mic", title: "Microphone", subtitle: description)
            Toggle("Share this Mac's microphone", isOn: $flow.wantsMic)
                .toggleStyle(.switch)
                .disabled(flow.busy)
            if flow.micEnabled != flow.wantsMic && flow.canContinue {
                Text(flow.wantsMic ? "Choose Continue to enable sharing on this Mac." : "Sharing is still on. Choose Continue to turn it off.")
                    .font(.callout).foregroundStyle(.secondary)
            }
            if flow.wantsMic {
                GroupBox {
                    VStack(alignment: .leading, spacing: 10) {
                        switch flow.microphone {
                        case .granted:
                            StatusLine(kind: .good, text: "Seam can use the microphone.")
                        case .notDetermined:
                            StatusLine(kind: .neutral, text: "macOS will ask you once.")
                            Button("Allow Microphone Access") { Task { await flow.requestMicrophone() } }
                        case .denied:
                            StatusLine(kind: .warn, text: "Microphone access is turned off for Seam.")
                            Button("Open Microphone Settings") { Task { await flow.requestMicrophone() } }
                        case .restricted:
                            StatusLine(kind: .warn, text: "This Mac restricts microphone access. You can continue without it.")
                        }
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(6)
                }
                Text(flow.microphone == .granted
                     ? "Leave this off if another tool already sends this Mac’s microphone to Linux."
                     : "Choose Skip to keep the current setting without granting access.")
                    .font(.callout).foregroundStyle(.secondary)
                LinuxMicHelp()
            } else {
                Text("You can turn it on later under Settings, Features.")
                    .font(.callout).foregroundStyle(.secondary)
            }
        }
    }
}

private struct PairingPage: View {
    let model: AppModel

    var body: some View {
        VStack(alignment: .leading, spacing: 16) {
            PageHeader(symbol: "link", title: "Pair a Machine",
                       subtitle: "Confirm only if all six digits match on both screens.")
            if model.setup.pairedPeer == nil, let known = model.setup.edgeTarget {
                StatusLine(kind: .good, text: "Already paired with \(known). Continue, or pair another machine.")
            }
            PairSheet(model: model, embedded: true)
            if let name = model.setup.pairedPeer, model.setup.pairedMachine == nil {
                Text("Waiting for the helper to confirm \(name)’s identity. If it changed, pair again.")
                    .font(.callout).foregroundStyle(.secondary)
            } else if let name = model.setup.completionTarget,
                      let peer = model.setup.knownPeers.first(where: { $0.name == name }), peer.addr == nil, !peer.connected {
                SetupPeerAddress(model: model, name: name)
                    .id(peer.fingerprint)
            }
        }
    }
}

private struct SetupPeerAddress: View {
    let model: AppModel
    let name: String
    @State private var address = ""
    @State private var saving = false
    @State private var error: String?

    var body: some View {
        let value = address.trimmingCharacters(in: .whitespacesAndNewlines)
        let valid = PeerAddress.isValid(value)
        GroupBox {
            VStack(alignment: .leading, spacing: 8) {
                Text("Add \(name)’s address").font(.headline)
                Text("Another Mac can connect to you. To initiate the connection here, enter the other machine’s IP address and Seam port.")
                    .font(.callout).foregroundStyle(.secondary)
                HStack {
                    TextField("Machine address", text: $address, prompt: Text("192.0.2.10:7461"))
                        .textFieldStyle(.roundedBorder)
                        .labelsHidden()
                        .disabled(saving)
                    Button(saving ? "Saving…" : "Save Address") {
                        saving = true
                        error = nil
                        Task {
                            defer { saving = false }
                            do {
                                try await model.setPeerAddress(name, value)
                            } catch {
                                self.error = error.localizedDescription
                            }
                        }
                    }
                    .disabled(!valid || saving)
                }
                if !value.isEmpty, !valid {
                    Text(PeerAddress.hint).font(.callout).foregroundStyle(.orange)
                }
                if let error { CommandErrorLabel(message: error) }
            }
            .padding(6)
        }
    }
}

private struct EdgePage: View {
    @Bindable var flow: SetupFlow

    var body: some View {
        let peer: String = flow.edgeTarget ?? "the other machine"
        VStack(alignment: .leading, spacing: 12) {
            PageHeader(symbol: "rectangle.split.2x1", title: "Where Is \(peer)?",
                       subtitle: "Choose the edge you’ll cross to reach the other screen.")
            HStack(spacing: 12) {
                EdgeChoice(edge: "left", peer: peer, selected: flow.edge == "left") { flow.edge = "left" }
                EdgeChoice(edge: "right", peer: peer, selected: flow.edge == "right") { flow.edge = "right" }
            }
            HStack(spacing: 12) {
                EdgeChoice(edge: "top", peer: peer, selected: flow.edge == "top") { flow.edge = "top" }
                EdgeChoice(edge: "bottom", peer: peer, selected: flow.edge == "bottom") { flow.edge = "bottom" }
            }
            Text("For part of an edge or several monitors, open Settings, Displays.")
                .font(.callout).foregroundStyle(.secondary)
        }
    }
}

private struct EdgeChoice: View {
    let edge: String
    let peer: String
    let selected: Bool
    let action: () -> Void

    private var label: String {
        switch edge {
        case "left": "Left of this Mac"
        case "right": "Right of this Mac"
        case "top": "Above this Mac"
        case "bottom": "Below this Mac"
        default: edge
        }
    }

    var body: some View {
        Button(action: action) {
            VStack(spacing: 6) {
                diagram.frame(height: 70)
                Label(label, systemImage: selected ? "checkmark.circle.fill" : "circle")
                    .font(.headline)
                    .foregroundStyle(selected ? Color.accentColor : .primary)
            }
            .frame(maxWidth: .infinity)
            .padding(.vertical, 6)
            .background(RoundedRectangle(cornerRadius: 10).fill(selected ? Color.accentColor.opacity(0.12) : Color.clear))
            .overlay(RoundedRectangle(cornerRadius: 10)
                .strokeBorder(selected ? Color.accentColor : Color.secondary.opacity(0.35), lineWidth: selected ? 2 : 1))
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityLabel(label)
        .accessibilityAddTraits(selected ? .isSelected : [])
    }

    @ViewBuilder private var diagram: some View {
        if edge == "top" || edge == "bottom" {
            VStack(spacing: 4) {
                if edge == "top" { screen(peer, symbol: "display") }
                screen("This Mac", symbol: "desktopcomputer")
                if edge == "bottom" { screen(peer, symbol: "display") }
            }
        } else {
            HStack(spacing: 8) {
                if edge == "left" { screen(peer, symbol: "display") }
                screen("This Mac", symbol: "desktopcomputer")
                if edge == "right" { screen(peer, symbol: "display") }
            }
        }
    }

    private func screen(_ name: String, symbol: String) -> some View {
        VStack(spacing: 4) {
            Image(systemName: symbol).font(.system(size: 18)).frame(height: 18)
            Text(name).font(.caption).foregroundStyle(.secondary).lineLimit(1)
        }
        .frame(width: 92)
    }
}

private struct DonePage: View {
    let model: AppModel
    private var flow: SetupFlow { model.setup }
    private var completion: SetupFlow.Completion { flow.completion(status: model.status) }

    private var header: PageHeader {
        let name = flow.completionTarget ?? "the other machine"
        switch completion {
        case .disconnected:
            return PageHeader(symbol: "clock", title: "Waiting for Seam",
                              subtitle: "Check the menu bar. If Seam stays offline, open Settings, About to check the helper.")
        case .unpaired:
            return PageHeader(symbol: "link", title: "Pair When You’re Ready",
                              subtitle: "Choose **Finish**. Choose **Pair a Machine** on both Macs. Use **Listen** on one and **Connect** on the other. On Linux, run `seam pair --accept`.")
        case .missingAddress:
            return PageHeader(symbol: "network", title: "Waiting for a Connection",
                              subtitle: "Connect from the other Mac, or add its IP address and port in Settings, Peers.")
        case .offline:
            return PageHeader(symbol: "wifi.exclamationmark", title: "Waiting for \(name)",
                              subtitle: "Make sure Seam is running on both machines. Check the address in Settings, Peers if it stays offline.")
        case .remoteInputOff:
            return PageHeader(symbol: "keyboard", title: "Allow Control on the Other Mac",
                              subtitle: "On \(name), open Settings, Peers and edit this Mac. Enable **Allow control of this Mac**. For both directions, do this on both Macs.")
        case .inputOff:
            return PageHeader(symbol: "keyboard", title: "Input Sharing Is Off",
                              subtitle: "You can use clipboard and audio sharing while your keyboard and mouse stay on this Mac.")
        case .paused:
            return PageHeader(symbol: "lock", title: "Input Sharing Is Paused",
                              subtitle: "Leave the secure field on this Mac, then try crossing again.")
        case .checkDisplays:
            return PageHeader(symbol: "display.2", title: "Check Your Displays",
                              subtitle: "In Settings, Displays, add or edit a seam to \(name). Choose an open edge on a connected Mac display.")
        case .missingDestination:
            return PageHeader(symbol: "display.trianglebadge.exclamationmark", title: "Peer Display Disconnected",
                              subtitle: "Reconnect the display on \(name), or open Settings, Displays and choose a connected destination.")
        case .unreadableRules:
            return PageHeader(symbol: "exclamationmark.triangle", title: "Can’t Read Your Saved Seams",
                              subtitle: "Saving is paused to protect your layout. Check the error in Settings, Displays and confirm the app and helper versions in About.")
        case .customEdge:
            return PageHeader(symbol: "display.2", title: "Custom Seams Take Priority",
                              subtitle: "Your saved edge won’t work with the current layout. Open Settings, Displays to check where to cross to \(name).")
        case .ready:
            return PageHeader(symbol: "checkmark.seal", title: "Ready to Cross",
                              subtitle: "Move the pointer across the screen edge to use your keyboard and mouse on \(name). Press **Control + Option + Esc** to come back.")
        }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 16) {
            header
            GroupBox {
                VStack(alignment: .leading, spacing: 10) {
                    if model.waitingForAccessibility {
                        StatusLine(kind: .warn, text: model.accessibilityFallbackMessage)
                    } else if let status = model.status {
                        StatusLine(kind: completion == .ready ? .good : .neutral,
                                   text: status.input ? "Keyboard and mouse sharing enabled" : "Keyboard and mouse stay on this Mac")
                    }
                    if let mic = model.status?.features["mic"] {
                        StatusLine(kind: mic ? .good : .neutral, text: mic ? "Microphone enabled on this Mac. Enable it on Linux too." : "Microphone sharing off")
                    } else {
                        StatusLine(kind: .neutral, text: "Microphone sharing status unavailable")
                    }
                    if completion == .unpaired {
                        StatusLine(kind: .neutral, text: "No machine selected")
                    } else if completion != .disconnected, let peer = flow.completionTarget {
                        StatusLine(kind: completion == .offline ? .warn : .good, text: "Paired with \(peer)")
                    }
                    if let edge = flow.savedEdge, completion != .unpaired, completion != .disconnected,
                       model.status?.seams.contains(where: { $0.peer == flow.edgeTarget }) == false {
                        let desc = switch edge {
                        case "left": "left of this Mac"
                        case "right": "right of this Mac"
                        case "top": "above this Mac"
                        case "bottom": "below this Mac"
                        default: edge
                        }
                        StatusLine(kind: .neutral, text: "Saved edge: \(desc)")
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(6)
            }
            Text("Choose Set Up Seam in the menu bar to revisit these choices.")
                .font(.callout).foregroundStyle(.secondary)
        }
    }
}
